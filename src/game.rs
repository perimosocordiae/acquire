use std::cmp::Reverse;

use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};

// Grid cells named from 1-A to 12-I.
const GRID_WIDTH: usize = 12;
const GRID_HEIGHT: usize = 9;
pub const MAX_NUM_CHAINS: usize = 7;
const STOCKS_PER_CHAIN: usize = 25;
pub(crate) const BUY_LIMIT: usize = 3;
const HAND_SIZE: usize = 6;
pub(crate) const SAFE_CHAIN_SIZE: usize = 11;
const DUMMY_CHAIN_INDEX: usize = 999;

// Contains (row, col) indices.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Tile(usize, usize);
impl std::fmt::Debug for Tile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let row = (b'A' + self.0 as u8) as char;
        let col = 1 + self.1;
        write!(f, "{}-{}", col, row)
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Player {
    pub cash: usize,
    pub stocks: [usize; MAX_NUM_CHAINS],
    pub tiles: Vec<Tile>,
}
impl Player {
    fn new(cash: usize, tiles: Vec<Tile>) -> Self {
        Self {
            cash,
            stocks: [0; MAX_NUM_CHAINS],
            tiles,
        }
    }
    fn display(&self, chain_names: &[String]) -> String {
        format!(
            "Cash: ${}, Stocks: [{}], Tiles: [{}]",
            self.cash,
            self.stocks
                .iter()
                .enumerate()
                .filter(|(_, num_stocks)| **num_stocks > 0)
                .map(|(i, &num_stocks)| format!("{}: {}", chain_names[i], num_stocks))
                .collect::<Vec<String>>()
                .join(", "),
            self.tiles
                .iter()
                .map(|t| format!("{:?}", t))
                .collect::<Vec<String>>()
                .join(", ")
        )
    }
    pub fn total_shares(&self) -> usize {
        self.stocks.iter().sum()
    }
    pub fn num_tiles(&self) -> usize {
        self.tiles.len()
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
enum GridCell {
    Empty = 0,
    Hotel = 1,
    Chain0 = 2,
    Chain1 = 3,
    Chain2 = 4,
    Chain3 = 5,
    Chain4 = 6,
    Chain5 = 7,
    Chain6 = 8,
    Dummy = 99,
}
impl GridCell {
    fn from_chain_idx(chain_idx: usize) -> Self {
        match chain_idx {
            0 => GridCell::Chain0,
            1 => GridCell::Chain1,
            2 => GridCell::Chain2,
            3 => GridCell::Chain3,
            4 => GridCell::Chain4,
            5 => GridCell::Chain5,
            6 => GridCell::Chain6,
            _ => panic!("Invalid chain index"),
        }
    }
    fn to_chain_index(self) -> Option<usize> {
        match self {
            GridCell::Chain0 => Some(0),
            GridCell::Chain1 => Some(1),
            GridCell::Chain2 => Some(2),
            GridCell::Chain3 => Some(3),
            GridCell::Chain4 => Some(4),
            GridCell::Chain5 => Some(5),
            GridCell::Chain6 => Some(6),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum TurnPhase {
    // Player has not yet placed a tile. Payload: playable tile indices.
    PlaceTile(Vec<usize>),
    // Player's tile is creating a new chain. Payload: (tile, available chains).
    CreateChain(Tile, Vec<usize>),
    // 2+ existing chains are merging.
    // Payload: (choices for the winning chain, all merging chains).
    PickWinningChain(Vec<usize>, Vec<usize>),
    // Chain merger bonuses are being distributed.
    // Payload: (winning chain, remaining chains to merge, bonus amounts)
    DistributeBonuses(usize, Vec<usize>, Vec<usize>),
    // Post-merger stock disposal.
    // Payload: (winning chain, remaining chains to merge, player idx)
    ResolveMerger(usize, Vec<usize>, usize),
    // Buy phase. Payload indicates the number of buyable stocks per chain.
    BuyStock([usize; MAX_NUM_CHAINS]),
    // Game over. Payload indicates each player's final value.
    GameOver(Vec<usize>),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum TurnAction {
    // Payload: tile index.
    PlaceTile(usize),
    // Payload: chain index.
    CreateChain(usize),
    // Payload: chain index.
    PickWinningChain(usize),
    // No payload.
    AcceptBonus,
    // Payload: (sell amount, trade amount).
    ResolveMerger(usize, usize),
    // Payload: stocks bought per chain.
    BuyStock([usize; MAX_NUM_CHAINS]),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TurnState {
    pub player: usize,
    pub phase: TurnPhase,
}

enum TilePlayability {
    Playable,
    TemporarilyUnplayable,
    PermanentlyUnplayable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TileEffect {
    LoneHotel,
    CreateChain {
        initial_size: usize,
    },
    GrowChain {
        chain: usize,
        added: usize,
        new_size: usize,
    },
    MergeChains {
        winners: Vec<usize>,
        chains: Vec<usize>,
        added_hotels: usize,
    },
}

/// Public spatial board metrics computed from empty cells on the 9x12 grid.
#[derive(Debug, Default)]
pub(crate) struct SpatialMetrics {
    /// Number of empty cells that would merge chain `c` as a (possible) loser.
    pub(crate) merge_loser_triggers: [usize; MAX_NUM_CHAINS],
    /// Number of empty cells that would grow chain `c` without merging.
    pub(crate) grow_triggers: [usize; MAX_NUM_CHAINS],
    /// Number of empty cells that would merge `c` into a bigger chain with higher stock price
    /// (weighted by approximate 2:1 arbitrage upside).
    pub(crate) merge_arb_triggers: [f64; MAX_NUM_CHAINS],
}

#[derive(Serialize, Deserialize, Clone)]
pub struct BoardState {
    grid: [[GridCell; GRID_WIDTH]; GRID_HEIGHT],
    chain_sizes: [usize; MAX_NUM_CHAINS],
    stock_market: [usize; MAX_NUM_CHAINS],
    chain_names: [String; MAX_NUM_CHAINS],
}
impl std::fmt::Display for BoardState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for col in 0..=GRID_WIDTH {
            write!(f, "{}", col % 10)?;
        }
        writeln!(f)?;
        for (i, row) in self.grid.iter().enumerate() {
            write!(f, "{}", (b'A' + i as u8) as char)?;
            for cell in row.iter() {
                match cell {
                    GridCell::Empty => write!(f, "_")?,
                    GridCell::Hotel => write!(f, "*")?,
                    GridCell::Dummy => write!(f, "X")?,
                    _ => {
                        let name = &self.chain_names[cell.to_chain_index().unwrap()];
                        write!(f, "{}", name.chars().next().unwrap_or('?'))?
                    }
                }
            }
            writeln!(f)?;
        }
        writeln!(f, "Stock market: {:?}", self.stock_market)?;
        writeln!(f, "Chain sizes: {:?}", self.chain_sizes)
    }
}
impl BoardState {
    pub fn num_neighbors(&self, tile: Tile) -> usize {
        grid_neighbors(tile, &self.grid).len()
    }
    pub(crate) fn chain_sizes(&self) -> &[usize; MAX_NUM_CHAINS] {
        &self.chain_sizes
    }
    pub(crate) fn spatial_metrics(&self) -> SpatialMetrics {
        let mut metrics = SpatialMetrics::default();
        for r in 0..GRID_HEIGHT {
            for c in 0..GRID_WIDTH {
                if self.grid[r][c] != GridCell::Empty {
                    continue;
                }
                let neighbors = grid_neighbors(Tile(r, c), &self.grid);
                if neighbors.is_empty() {
                    continue;
                }
                let mut chain_mask = 0u8;
                let mut lone_hotels = 0;
                for &(_, cell) in neighbors.as_slice() {
                    if let Some(idx) = cell.to_chain_index() {
                        chain_mask |= 1 << idx;
                    } else if cell == GridCell::Hotel {
                        lone_hotels += 1;
                    }
                }
                match chain_mask.count_ones() {
                    0 => {}
                    1 => {
                        let idx = chain_mask.trailing_zeros() as usize;
                        metrics.grow_triggers[idx] += 1;
                    }
                    _ => {
                        // Skip permanently unplayable double-safe merges.
                        let mut num_safe = 0;
                        let mut max_size = 0;
                        let mut sum_sizes = 1 + lone_hotels;
                        for (i, &sz) in self.chain_sizes.iter().enumerate() {
                            if (chain_mask & (1 << i)) != 0 {
                                if sz >= SAFE_CHAIN_SIZE {
                                    num_safe += 1;
                                }
                                max_size = max_size.max(sz);
                                sum_sizes += sz;
                            }
                        }
                        if num_safe > 1 {
                            continue;
                        }
                        // Count tied winners.
                        let mut num_winners = 0;
                        let mut best_winner_price = 0;
                        for (i, &sz) in self.chain_sizes.iter().enumerate() {
                            if (chain_mask & (1 << i)) != 0 && sz == max_size {
                                num_winners += 1;
                                best_winner_price =
                                    best_winner_price.max(chain_stock_price(i, sum_sizes));
                            }
                        }
                        for (i, &sz) in self.chain_sizes.iter().enumerate() {
                            if (chain_mask & (1 << i)) != 0 && (sz < max_size || num_winners > 1) {
                                metrics.merge_loser_triggers[i] += 1;
                                let loser_price = chain_stock_price(i, sz);
                                if best_winner_price > 2 * loser_price {
                                    metrics.merge_arb_triggers[i] +=
                                        (best_winner_price - 2 * loser_price) as f64 / 200.0;
                                }
                            }
                        }
                    }
                }
            }
        }
        metrics
    }
    /// Returns a bitmask of chains within Manhattan distance 2 of `tile` (for evaluating LoneHotel setup).
    pub(crate) fn chains_within_two(&self, tile: Tile) -> u8 {
        let mut mask = 0u8;
        let r0 = tile.0 as isize;
        let c0 = tile.1 as isize;
        for dr in -2..=2isize {
            let max_dc = 2 - dr.abs();
            for dc in -max_dc..=max_dc {
                if dr == 0 && dc == 0 {
                    continue;
                }
                let r = r0 + dr;
                let c = c0 + dc;
                if r >= 0
                    && r < GRID_HEIGHT as isize
                    && c >= 0
                    && c < GRID_WIDTH as isize
                    && let Some(idx) = self.grid[r as usize][c as usize].to_chain_index()
                {
                    mask |= 1 << idx;
                }
            }
        }
        mask
    }
    pub(crate) fn tile_effect(&self, tile: Tile) -> TileEffect {
        let neighbors = grid_neighbors(tile, &self.grid);
        if neighbors.is_empty() {
            return TileEffect::LoneHotel;
        }
        let mut chain_mask = 0u8;
        let mut lone_hotels = 0;
        for &(_, cell) in neighbors.as_slice() {
            if let Some(idx) = cell.to_chain_index() {
                chain_mask |= 1 << idx;
            } else if cell == GridCell::Hotel {
                lone_hotels += 1;
            }
        }
        match chain_mask.count_ones() {
            0 => TileEffect::CreateChain {
                initial_size: 1 + lone_hotels,
            },
            1 => {
                let chain = chain_mask.trailing_zeros() as usize;
                let added = 1 + lone_hotels;
                TileEffect::GrowChain {
                    chain,
                    added,
                    new_size: self.chain_sizes[chain] + added,
                }
            }
            num_chains => {
                let mut chains = Vec::with_capacity(num_chains as usize);
                for i in 0..MAX_NUM_CHAINS {
                    if (chain_mask & (1 << i)) != 0 {
                        chains.push(i);
                    }
                }
                chains.sort_unstable_by_key(|&i| Reverse(self.chain_sizes[i]));
                let max_size = self.chain_sizes[chains[0]];
                let winners = chains
                    .iter()
                    .copied()
                    .filter(|&i| self.chain_sizes[i] == max_size)
                    .collect();
                TileEffect::MergeChains {
                    winners,
                    chains,
                    added_hotels: 1 + lone_hotels,
                }
            }
        }
    }
    fn tile_playability(&self, tile: Tile) -> TilePlayability {
        // A tile cannot be played if it would merge two or more safe chains,
        // or if it would create an 8th chain.
        let neighbors = grid_neighbors(tile, &self.grid);
        if neighbors.is_empty() {
            return TilePlayability::Playable;
        }
        let mut chain_mask = 0u8;
        for &(_, cell) in neighbors.as_slice() {
            if let Some(idx) = cell.to_chain_index() {
                chain_mask |= 1 << idx;
            }
        }
        // Check for new chain creation.
        if chain_mask == 0 {
            return if self.chain_sizes.contains(&0) {
                TilePlayability::Playable
            } else {
                TilePlayability::TemporarilyUnplayable
            };
        }
        // Check for safe neighbor chains.
        let mut num_safe_neighbors = 0;
        for (i, &size) in self.chain_sizes.iter().enumerate() {
            if (chain_mask & (1 << i)) != 0 && size >= SAFE_CHAIN_SIZE {
                num_safe_neighbors += 1;
            }
        }
        if num_safe_neighbors <= 1 {
            TilePlayability::Playable
        } else {
            TilePlayability::PermanentlyUnplayable
        }
    }
}

pub struct GameState {
    pub board: BoardState,
    pub players: Vec<Player>,
    pub turn_state: TurnState,
    unclaimed_tiles: Vec<Tile>,
}
impl std::fmt::Display for GameState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, p) in self.players.iter().enumerate() {
            writeln!(f, "Player {}: value = ${}", i, self.player_value(i))?;
            writeln!(f, "  {}", p.display(&self.board.chain_names))?;
        }
        write!(f, "{}", self.board)?;
        writeln!(f, "{:?}", self.turn_state)
    }
}
impl GameState {
    pub fn new(
        num_players: usize,
        rng: &mut impl rand::Rng,
        chain_names: [String; MAX_NUM_CHAINS],
    ) -> Self {
        let mut unclaimed_tiles = (0..GRID_HEIGHT)
            .flat_map(|row| (0..GRID_WIDTH).map(move |col| Tile(row, col)))
            .collect::<Vec<Tile>>();
        unclaimed_tiles.shuffle(rng);
        let players = (0..num_players)
            .map(|_| {
                Player::new(
                    6000,
                    unclaimed_tiles.split_off(unclaimed_tiles.len() - HAND_SIZE),
                )
            })
            .collect();
        let mut grid = [[GridCell::Empty; GRID_WIDTH]; GRID_HEIGHT];
        // Add random non-adjacent tiles to the grid.
        {
            let mut num_added = 0;
            let mut tmp_tiles = Vec::new();
            while num_added < num_players {
                let tile = unclaimed_tiles.pop().unwrap();
                if grid_neighbors(tile, &grid).is_empty() {
                    grid[tile.0][tile.1] = GridCell::Hotel;
                    num_added += 1;
                } else {
                    tmp_tiles.push(tile);
                }
            }
            if !tmp_tiles.is_empty() {
                unclaimed_tiles.append(&mut tmp_tiles);
                unclaimed_tiles.shuffle(rng);
            }
        }
        let board = BoardState {
            grid,
            chain_sizes: [0; MAX_NUM_CHAINS],
            stock_market: [STOCKS_PER_CHAIN; MAX_NUM_CHAINS],
            chain_names,
        };
        let turn_state = TurnState {
            player: rng.random_range(0..num_players),
            phase: TurnPhase::PlaceTile((0..HAND_SIZE).collect()),
        };
        Self {
            board,
            players,
            turn_state,
            unclaimed_tiles,
        }
    }
    pub fn from_parts(
        board: BoardState,
        players: Vec<Player>,
        turn_state: TurnState,
        unclaimed_tiles: Vec<Tile>,
    ) -> Self {
        Self {
            board,
            players,
            turn_state,
            unclaimed_tiles,
        }
    }
    pub fn num_unclaimed_tiles(&self) -> usize {
        self.unclaimed_tiles.len()
    }
    pub fn take_turn(&mut self, action: TurnAction) -> Result<bool, String> {
        match action {
            TurnAction::PlaceTile(idx) => self.place_tile(idx),
            TurnAction::CreateChain(idx) => self.create_chain(idx),
            TurnAction::PickWinningChain(idx) => self.pick_winning_chain(idx),
            TurnAction::AcceptBonus => self.award_bonuses(),
            TurnAction::ResolveMerger(sell, trade) => self.resolve_merger(sell, trade),
            TurnAction::BuyStock(stocks) => self.buy_stock(stocks),
        }?;
        Ok(matches!(self.turn_state.phase, TurnPhase::GameOver(_)))
    }
    fn available_stocks(&self) -> [usize; MAX_NUM_CHAINS] {
        let mut available_stocks = [0; MAX_NUM_CHAINS];
        for (i, &num_stocks) in self.board.stock_market.iter().enumerate() {
            if num_stocks > 0 && self.board.chain_sizes[i] > 1 {
                available_stocks[i] = num_stocks;
            }
        }
        available_stocks
    }
    pub fn market_shares(&self, chain_index: usize) -> usize {
        self.board.stock_market[chain_index]
    }
    pub fn stock_price(&self, chain_index: usize) -> usize {
        chain_stock_price(chain_index, self.board.chain_sizes[chain_index])
    }
    pub fn player_value(&self, player: usize) -> usize {
        let mut value = self.players[player].cash;
        for (chain_index, &num_stocks) in self.players[player].stocks.iter().enumerate() {
            if num_stocks > 0 {
                value += num_stocks * self.stock_price(chain_index);
            }
        }
        value
    }
    pub(crate) fn player_values(&self) -> Vec<usize> {
        (0..self.players.len())
            .map(|i| self.player_value(i))
            .collect()
    }
    pub(crate) fn current_player(&self) -> usize {
        match self.turn_state.phase {
            TurnPhase::ResolveMerger(_, _, idx) => idx,
            _ => self.turn_state.player,
        }
    }
    fn place_tile(&mut self, idx: usize) -> Result<(), String> {
        let TurnPhase::PlaceTile(valid_indices) = &self.turn_state.phase else {
            return Err(format!("Wrong phase: {:?}", self.turn_state.phase));
        };
        if !valid_indices.contains(&idx) {
            return Err(format!("Invalid tile index: {}", idx));
        }
        let tile = self.players[self.turn_state.player].tiles.remove(idx);
        // Check for neighboring chains or hotels.
        let neighbors = grid_neighbors(tile, &self.board.grid);
        if neighbors.is_empty() {
            // Just a single hotel.
            self.board.grid[tile.0][tile.1] = GridCell::Hotel;
            self.enter_buy_phase_or_next_player();
            return Ok(());
        }
        // Find unique neighboring chains using a bitmask.
        let mut chain_mask = 0u8;
        for &(_, cell) in neighbors.as_slice() {
            if let Some(chain_idx) = cell.to_chain_index() {
                chain_mask |= 1 << chain_idx;
            }
        }
        match chain_mask.count_ones() {
            // New chain.
            0 => {
                let available_chains = self
                    .board
                    .chain_sizes
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &size)| (size == 0).then_some(i))
                    .collect();
                self.turn_state.phase = TurnPhase::CreateChain(tile, available_chains);
            }
            // Joining an existing chain.
            1 => {
                let chain_index = chain_mask.trailing_zeros() as usize;
                let chain = GridCell::from_chain_idx(chain_index);
                self.board.grid[tile.0][tile.1] = chain;
                self.board.chain_sizes[chain_index] += 1;
                for &(t, cell) in neighbors.as_slice() {
                    if let GridCell::Hotel = cell {
                        self.board.grid[t.0][t.1] = chain;
                        self.board.chain_sizes[chain_index] += 1;
                    }
                }
                self.enter_buy_phase_or_next_player();
            }
            // Merging 2+ chains.
            num_chains => {
                let mut candidates = Vec::with_capacity(num_chains as usize);
                for i in 0..MAX_NUM_CHAINS {
                    if (chain_mask & (1 << i)) != 0 {
                        candidates.push(i);
                    }
                }
                // Sort candidates by chain size, descending.
                candidates.sort_unstable_by_key(|&i| Reverse(self.board.chain_sizes[i]));
                // Only the largest chain can be the winner of the merge.
                let max_chain_size = self.board.chain_sizes[candidates[0]];
                let winner_choices = candidates
                    .iter()
                    .copied()
                    .filter(|&i| self.board.chain_sizes[i] == max_chain_size)
                    .collect();
                // Assign newly-chained hotel tiles to a dummy chain.
                // This brings adjacent non-chain hotels into the chain, even
                // though the player may still need to decide which chain is
                // the winner of the merger.
                self.board.grid[tile.0][tile.1] = GridCell::Dummy;
                for &(t, c) in neighbors.as_slice() {
                    if let GridCell::Hotel = c {
                        self.board.grid[t.0][t.1] = GridCell::Dummy;
                    }
                }
                self.turn_state.phase = TurnPhase::PickWinningChain(winner_choices, candidates);
            }
        }
        Ok(())
    }
    fn create_chain(&mut self, chain_index: usize) -> Result<(), String> {
        let TurnPhase::CreateChain(tile, valid_indices) = &self.turn_state.phase else {
            return Err(format!("Wrong phase: {:?}", self.turn_state.phase));
        };
        if !valid_indices.contains(&chain_index) {
            return Err(format!("Invalid chain index: {}", chain_index));
        }
        if self.board.chain_sizes[chain_index] != 0 {
            return Err(format!("Chain {} already exists", chain_index));
        }
        let tile = *tile;
        let neighbors = grid_neighbors(tile, &self.board.grid);
        self.board.chain_sizes[chain_index] = 1 + neighbors.len();
        let chain = GridCell::from_chain_idx(chain_index);
        self.board.grid[tile.0][tile.1] = chain;
        for &(t, _) in neighbors.as_slice() {
            self.board.grid[t.0][t.1] = chain;
        }
        // Founder's bonus: one free stock.
        if self.board.stock_market[chain_index] > 0 {
            self.board.stock_market[chain_index] -= 1;
            self.players[self.turn_state.player].stocks[chain_index] += 1;
        }
        self.enter_buy_phase_or_next_player();
        Ok(())
    }
    fn pick_winning_chain(&mut self, chain_index: usize) -> Result<(), String> {
        let TurnPhase::PickWinningChain(valid_indices, merging_chains) = &self.turn_state.phase
        else {
            return Err(format!("Wrong phase: {:?}", self.turn_state.phase));
        };
        if !valid_indices.contains(&chain_index) {
            return Err(format!("Invalid chain index: {}", chain_index));
        }
        let loser_chains: Vec<usize> = merging_chains
            .iter()
            .copied()
            .filter(|&i| i != chain_index)
            .collect();
        let loser_mask = loser_chains.iter().fold(0u8, |mask, &i| mask | (1 << i));
        // Update the grid and count additions to the winning chain.
        let winner_chain = GridCell::from_chain_idx(chain_index);
        let mut new_hotels = 0;
        for row in &mut self.board.grid {
            for cell in row {
                if *cell == GridCell::Dummy {
                    *cell = winner_chain;
                    new_hotels += 1;
                } else if let Some(idx) = cell.to_chain_index()
                    && (loser_mask & (1 << idx)) != 0
                {
                    *cell = winner_chain;
                    new_hotels += 1;
                }
            }
        }
        // Update the winning chain's size.
        self.board.chain_sizes[chain_index] += new_hotels;

        // Pay bonuses to players who have stocks in the losing chains.
        let idx = loser_chains[0];
        let bonus_cash = calculate_bonuses(idx, self.stock_price(idx), &self.players);
        self.turn_state.phase = TurnPhase::DistributeBonuses(chain_index, loser_chains, bonus_cash);
        Ok(())
    }
    fn award_bonuses(&mut self) -> Result<(), String> {
        let TurnPhase::DistributeBonuses(winner_chain, loser_chains, bonus_cash) =
            &self.turn_state.phase
        else {
            return Err(format!("Wrong phase: {:?}", self.turn_state.phase));
        };
        // Deposit the bonus for each player.
        for (player, &bonus) in self.players.iter_mut().zip(bonus_cash) {
            player.cash += bonus;
        }
        if *winner_chain == DUMMY_CHAIN_INDEX {
            // It's the end of the game.
            if loser_chains.len() > 1 {
                // More bonuses to award.
                let idx = loser_chains[1];
                let remaining = loser_chains[1..].to_vec();
                let bonus_cash = calculate_bonuses(idx, self.stock_price(idx), &self.players);
                self.turn_state.phase =
                    TurnPhase::DistributeBonuses(DUMMY_CHAIN_INDEX, remaining, bonus_cash);
            } else {
                self.turn_state.phase = TurnPhase::GameOver(self.player_values());
            }
        } else {
            // Ask the player to sell/trade shares of the first losing chain.
            self.turn_state.phase = TurnPhase::ResolveMerger(
                *winner_chain,
                loser_chains.to_vec(),
                self.turn_state.player,
            );
        }
        Ok(())
    }
    fn resolve_merger(&mut self, sell_amount: usize, trade_amount: usize) -> Result<(), String> {
        let TurnPhase::ResolveMerger(winner_chain, loser_chains, selling_player) =
            &self.turn_state.phase
        else {
            return Err(format!("Wrong phase: {:?}", self.turn_state.phase));
        };
        let winner_chain = *winner_chain;
        let selling_player = *selling_player;
        let loser_index = loser_chains[0];
        let loser_price = self.stock_price(loser_index);

        if !trade_amount.is_multiple_of(2) {
            return Err(format!("Trade amount must be even, got {}.", trade_amount));
        }
        let Some(num_not_kept) = sell_amount.checked_add(trade_amount) else {
            return Err("Invalid sell/trade amount.".to_string());
        };
        let num_traded = trade_amount / 2;
        // Validate that the selling player has enough stocks to sell / trade.
        let prev_stocks = self.players[selling_player].stocks[loser_index];
        if prev_stocks < num_not_kept {
            return Err(format!(
                "Cannot sell/trade {} stocks of {}, only have {} total.",
                num_not_kept, self.board.chain_names[loser_index], prev_stocks
            ));
        }
        // Validate that there are enough winner chain stocks to trade for.
        if num_traded > self.board.stock_market[winner_chain] {
            return Err(format!(
                "Cannot trade {} stocks of {}, market has {} available.",
                num_traded,
                self.board.chain_names[winner_chain],
                self.board.stock_market[winner_chain]
            ));
        }

        self.players[selling_player].stocks[loser_index] -= num_not_kept;
        self.players[selling_player].cash += loser_price * sell_amount;
        self.board.stock_market[loser_index] += num_not_kept;
        self.board.stock_market[winner_chain] -= num_traded;
        self.players[selling_player].stocks[winner_chain] += num_traded;

        let next_player = (selling_player + 1) % self.players.len();
        if next_player == self.turn_state.player {
            // This merger is complete.
            self.board.chain_sizes[loser_index] = 0;
            if loser_chains.len() > 1 {
                // There are more mergers to resolve.
                let idx = loser_chains[1];
                let remaining = loser_chains[1..].to_vec();
                let bonus_cash = calculate_bonuses(idx, self.stock_price(idx), &self.players);
                self.turn_state.phase =
                    TurnPhase::DistributeBonuses(winner_chain, remaining, bonus_cash);
            } else {
                // All mergers are resolved, move on to the buy phase.
                self.enter_buy_phase_or_next_player();
            }
        } else {
            // Let the next player resolve the merger.
            self.turn_state.phase =
                TurnPhase::ResolveMerger(winner_chain, loser_chains.clone(), next_player);
        }
        Ok(())
    }
    fn buy_stock(&mut self, buy_order: [usize; MAX_NUM_CHAINS]) -> Result<(), String> {
        let TurnPhase::BuyStock(available) = &self.turn_state.phase else {
            return Err(format!("Wrong phase: {:?}", self.turn_state.phase));
        };
        let total_bought = buy_order
            .iter()
            .try_fold(0usize, |acc, &n| acc.checked_add(n))
            .ok_or_else(|| "Too many stocks bought".to_string())?;
        if total_bought > BUY_LIMIT {
            return Err(format!("Too many stocks bought: {}", total_bought));
        }
        for (chain_index, &num_stocks) in buy_order.iter().enumerate() {
            if available[chain_index] < num_stocks {
                return Err(format!(
                    "Not enough stocks available for chain {}: {} < {}",
                    chain_index, available[chain_index], num_stocks
                ));
            }
        }
        let mut cash_spent = 0;
        for (chain_index, &num_stocks) in buy_order.iter().enumerate() {
            if num_stocks > 0 {
                cash_spent += self.stock_price(chain_index) * num_stocks;
            }
        }
        let player = &mut self.players[self.turn_state.player];
        if cash_spent > player.cash {
            return Err(format!(
                "Not enough cash to buy stocks. Price: ${} > Cash: ${}",
                cash_spent, player.cash
            ));
        }
        player.cash -= cash_spent;
        for (chain_index, num_stocks) in buy_order.iter().enumerate() {
            player.stocks[chain_index] += num_stocks;
            self.board.stock_market[chain_index] -= num_stocks;
        }
        self.next_player();
        Ok(())
    }
    fn enter_buy_phase_or_next_player(&mut self) {
        let available_stocks = self.available_stocks();
        if available_stocks.iter().any(|&x| x > 0) {
            self.turn_state.phase = TurnPhase::BuyStock(available_stocks);
        } else {
            self.next_player();
        }
    }
    fn replenish_hand(&mut self, player_idx: usize) {
        self.players[player_idx].tiles.retain(|&tile| {
            !matches!(
                self.board.tile_playability(tile),
                TilePlayability::PermanentlyUnplayable
            )
        });
        while self.players[player_idx].tiles.len() < HAND_SIZE {
            let Some(tile) = self.unclaimed_tiles.pop() else {
                break;
            };
            if !matches!(
                self.board.tile_playability(tile),
                TilePlayability::PermanentlyUnplayable
            ) {
                self.players[player_idx].tiles.push(tile);
            }
        }
    }
    fn any_player_can_eventually_play(&self) -> bool {
        if self.players.iter().any(|p| {
            p.tiles
                .iter()
                .any(|&t| matches!(self.board.tile_playability(t), TilePlayability::Playable))
        }) {
            return true;
        }
        let unclaimed_has_playable = self
            .unclaimed_tiles
            .iter()
            .any(|&t| matches!(self.board.tile_playability(t), TilePlayability::Playable));
        if !unclaimed_has_playable {
            return false;
        }
        self.players.iter().any(|p| {
            p.tiles.len() < HAND_SIZE
                || p.tiles.iter().any(|&t| {
                    matches!(
                        self.board.tile_playability(t),
                        TilePlayability::PermanentlyUnplayable
                    )
                })
        })
    }
    fn start_end_game(&mut self) {
        let active_chains: Vec<usize> = self
            .board
            .chain_sizes
            .iter()
            .enumerate()
            .filter_map(|(i, &size)| (size > 0).then_some(i))
            .collect();
        if let Some(&idx) = active_chains.first() {
            let bonus_cash = calculate_bonuses(idx, self.stock_price(idx), &self.players);
            self.turn_state.phase =
                TurnPhase::DistributeBonuses(DUMMY_CHAIN_INDEX, active_chains, bonus_cash);
        } else {
            self.turn_state.phase = TurnPhase::GameOver(self.player_values());
        }
    }
    fn next_player(&mut self) {
        // Discard permanently unplayable tiles and replenish up to HAND_SIZE.
        self.replenish_hand(self.turn_state.player);

        // Check for game over conditions.
        if is_endgame_sizes(&self.board.chain_sizes) {
            self.start_end_game();
            return;
        }

        // Advance to the next player's turn and refresh any dead tiles in their hand.
        self.turn_state.player = (self.turn_state.player + 1) % self.players.len();
        self.replenish_hand(self.turn_state.player);
        let playable_tiles = self.players[self.turn_state.player]
            .tiles
            .iter()
            .enumerate()
            .filter_map(|(i, &tile)| match self.board.tile_playability(tile) {
                TilePlayability::Playable => Some(i),
                _ => None,
            })
            .collect::<Vec<usize>>();
        if playable_tiles.is_empty() {
            if !self.any_player_can_eventually_play() {
                self.start_end_game();
                return;
            }
            self.enter_buy_phase_or_next_player();
        } else {
            self.turn_state.phase = TurnPhase::PlaceTile(playable_tiles);
        }
    }
}

pub(crate) fn is_endgame_sizes(chain_sizes: &[usize; MAX_NUM_CHAINS]) -> bool {
    let max_chain_size = *chain_sizes.iter().max().unwrap();
    max_chain_size > 40
        || (max_chain_size >= SAFE_CHAIN_SIZE
            && chain_sizes
                .iter()
                .all(|&size| size >= SAFE_CHAIN_SIZE || size == 0))
}

fn split_bonus(bonus: usize, num_recipients: usize) -> usize {
    // Divide evenly and round up to the nearest 100.
    (bonus / num_recipients).next_multiple_of(100)
}

pub(crate) fn calculate_bonuses_into(
    counts: &[usize],
    stock_price: usize,
    cash_gained: &mut [usize],
) {
    cash_gained.fill(0);
    let mut max_held = 0;
    let mut max_count = 0;
    let mut second_held = 0;
    let mut second_count = 0;

    for &held in counts {
        if held == 0 {
            continue;
        }
        if held > max_held {
            second_held = max_held;
            second_count = max_count;
            max_held = held;
            max_count = 1;
        } else if held == max_held {
            max_count += 1;
        } else if held > second_held {
            second_held = held;
            second_count = 1;
        } else if held == second_held {
            second_count += 1;
        }
    }

    if max_held == 0 {
        return;
    }

    let majority_bonus = stock_price * 10;
    let second_bonus = majority_bonus / 2;

    if max_count > 1 {
        // Bonuses are summed in the case of a tie for first place.
        let share = split_bonus(majority_bonus + second_bonus, max_count);
        for (cash, &held) in cash_gained.iter_mut().zip(counts) {
            if held == max_held {
                *cash += share;
            }
        }
    } else if second_held == 0 {
        // If the majority holder is the only holder, give them
        // the second bonus as well.
        let total = majority_bonus + second_bonus;
        for (cash, &held) in cash_gained.iter_mut().zip(counts) {
            if held == max_held {
                *cash += total;
            }
        }
    } else {
        let second_share = split_bonus(second_bonus, second_count);
        for (cash, &held) in cash_gained.iter_mut().zip(counts) {
            if held == max_held {
                *cash += majority_bonus;
            } else if held == second_held {
                *cash += second_share;
            }
        }
    }
}

// Given a stock and its price, calculate the bonuses to be awarded to players.
pub(crate) fn calculate_bonuses(
    stock_index: usize,
    stock_price: usize,
    players: &[Player],
) -> Vec<usize> {
    let counts: Vec<usize> = players.iter().map(|p| p.stocks[stock_index]).collect();
    let mut cash_gained = vec![0; players.len()];
    calculate_bonuses_into(&counts, stock_price, &mut cash_gained);
    cash_gained
}

pub(crate) fn chain_stock_price(chain_index: usize, chain_size: usize) -> usize {
    let price = match chain_size {
        0 => return 0,
        2..=6 => chain_size * 100,
        7..=10 => 600,
        11..=20 => 700,
        21..=30 => 800,
        31..=40 => 900,
        41.. => 1000,
        _ => panic!("Invalid chain size"),
    };
    match chain_index {
        0..=1 => price,
        2..=4 => price + 100,
        5..=6 => price + 200,
        _ => panic!("Invalid chain index"),
    }
}

#[derive(Debug, PartialEq)]
struct Neighbors {
    items: [(Tile, GridCell); 4],
    len: usize,
}
impl Neighbors {
    fn new() -> Self {
        Self {
            items: [(Tile(0, 0), GridCell::Empty); 4],
            len: 0,
        }
    }
    fn push(&mut self, item: (Tile, GridCell)) {
        self.items[self.len] = item;
        self.len += 1;
    }
    fn as_slice(&self) -> &[(Tile, GridCell)] {
        &self.items[..self.len]
    }
    fn len(&self) -> usize {
        self.len
    }
    fn is_empty(&self) -> bool {
        self.len == 0
    }
}

fn grid_neighbors(tile: Tile, grid: &[[GridCell; GRID_WIDTH]; GRID_HEIGHT]) -> Neighbors {
    let mut neighbors = Neighbors::new();
    let mut maybe_push = |r: usize, c: usize| {
        let cell = grid[r][c];
        if cell != GridCell::Empty {
            neighbors.push((Tile(r, c), cell));
        }
    };
    if tile.0 > 0 {
        maybe_push(tile.0 - 1, tile.1);
    }
    if tile.0 < GRID_HEIGHT - 1 {
        maybe_push(tile.0 + 1, tile.1);
    }
    if tile.1 > 0 {
        maybe_push(tile.0, tile.1 - 1);
    }
    if tile.1 < GRID_WIDTH - 1 {
        maybe_push(tile.0, tile.1 + 1);
    }
    neighbors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_debug() {
        assert_eq!(format!("{:?}", Tile(0, 0)), "1-A");
        assert_eq!(format!("{:?}", Tile(0, 9)), "10-A");
        assert_eq!(format!("{:?}", Tile(1, 0)), "1-B");
        assert_eq!(format!("{:?}", Tile(9, 9)), "10-J");
    }

    #[test]
    fn player_display() {
        let chain_names = ["A".to_string(), "B".to_string(), "C".to_string()];
        assert_eq!(
            Player::new(0, vec![]).display(&chain_names),
            "Cash: $0, Stocks: [], Tiles: []"
        );
        assert_eq!(
            Player::new(500, vec![Tile(1, 1)]).display(&chain_names),
            "Cash: $500, Stocks: [], Tiles: [2-B]"
        );
        let mut p = Player::new(100, vec![Tile(1, 1), Tile(2, 2)]);
        p.stocks[1] = 13;
        assert_eq!(
            p.display(&chain_names),
            "Cash: $100, Stocks: [B: 13], Tiles: [2-B, 3-C]"
        );
    }

    #[test]
    fn gridcell_roundtrip() {
        for i in 0..MAX_NUM_CHAINS {
            assert_eq!(GridCell::from_chain_idx(i).to_chain_index(), Some(i));
        }
        assert_eq!(GridCell::Dummy.to_chain_index(), None);
        assert_eq!(GridCell::Hotel.to_chain_index(), None);
        assert_eq!(GridCell::Empty.to_chain_index(), None);
    }

    fn make_game() -> GameState {
        let chain_names = [
            "K".to_owned(),
            "L".to_owned(),
            "M".to_owned(),
            "N".to_owned(),
            "O".to_owned(),
            "P".to_owned(),
            "Q".to_owned(),
        ];
        let mut rng = rand::rng();
        GameState::new(2, &mut rng, chain_names)
    }

    #[test]
    fn game_display() {
        assert!(make_game().to_string().contains("Player 0: value = $6000"));
    }

    #[test]
    fn game_unclaimed_tiles() {
        assert_eq!(make_game().num_unclaimed_tiles(), 94);
    }

    #[test]
    fn splits_bonus() {
        // 1000 split 3 ways is rounded up to 400 each.
        assert_eq!(split_bonus(1000, 3), 400);
        // 100 to a single player.
        assert_eq!(split_bonus(100, 1), 100);
    }

    #[test]
    fn pay_bonuses_simple() {
        let mut players = [
            Player::new(0, vec![]),
            Player::new(100, vec![]),
            Player::new(200, vec![]),
        ];
        // Test the simple case of a single majority holder and single second place.
        players[0].stocks[3] = 1;
        players[1].stocks[3] = 4;
        players[2].stocks[3] = 3;
        let cash = calculate_bonuses(3, 300, &players);
        assert_eq!(cash[0], 0); // No bonus.
        assert_eq!(cash[1], 3000); // Majority bonus is 3000.
        assert_eq!(cash[2], 1500); // Second place bonus is 1500.
    }

    #[test]
    fn pay_bonuses_majority_tie() {
        let mut players = [
            Player::new(0, vec![]),
            Player::new(100, vec![]),
            Player::new(200, vec![]),
        ];
        // Tie for majority.
        players[0].stocks[2] = 7;
        players[1].stocks[3] = 3;
        players[2].stocks[3] = 3;
        let cash = calculate_bonuses(3, 300, &players);
        assert_eq!(cash[0], 0); // No bonus.
        assert_eq!(cash[1], 2300); // Combined bonus: 4500 / 2 => 2300
        assert_eq!(cash[2], 2300); // Combined bonus: 4500 / 2 => 2300
    }

    #[test]
    fn pay_bonuses_second_place_tie() {
        let mut players = [
            Player::new(0, vec![]),
            Player::new(100, vec![]),
            Player::new(200, vec![]),
        ];
        // Tie for second place.
        players[0].stocks[3] = 1;
        players[1].stocks[3] = 3;
        players[2].stocks[3] = 1;
        let cash = calculate_bonuses(3, 300, &players);
        assert_eq!(cash[0], 800); // Second place: 1500 / 2 => 800
        assert_eq!(cash[1], 3000); // Majority bonus is 3000.
        assert_eq!(cash[2], 800); // Second place: 1500 / 2 => 800
    }

    #[test]
    fn pay_bonuses_sole_majority() {
        let mut players = [
            Player::new(0, vec![]),
            Player::new(100, vec![]),
            Player::new(200, vec![]),
        ];
        // Only one player has any of the relevant stock.
        players[0].stocks[1] = 0;
        players[1].stocks[3] = 3;
        players[2].stocks[0] = 0;
        let cash = calculate_bonuses(3, 300, &players);
        assert_eq!(cash[0], 0); // No bonus.
        assert_eq!(cash[1], 4500); // Combined bonus: 4500
        assert_eq!(cash[2], 0); // No bonus.
    }

    #[test]
    fn computes_stock_price() {
        // Any chain of size 0 has a price of 0.
        assert_eq!(chain_stock_price(0, 0), 0);
        assert_eq!(chain_stock_price(3, 0), 0);
        assert_eq!(chain_stock_price(6, 0), 0);
        // Small chains scale linearly, plus some extra based on the chain index.
        assert_eq!(chain_stock_price(0, 2), 200);
        assert_eq!(chain_stock_price(3, 2), 300);
        assert_eq!(chain_stock_price(6, 6), 800);
        // Medium chains have a fixed price.
        assert_eq!(chain_stock_price(0, 7), 600);
        assert_eq!(chain_stock_price(0, 10), 600);
    }

    #[test]
    #[should_panic(expected = "Invalid chain size")]
    fn chain_stock_price_invalid_chain_size() {
        chain_stock_price(0, 1);
    }

    #[test]
    #[should_panic(expected = "Invalid chain index")]
    fn chain_stock_price_invalid_chain_index() {
        chain_stock_price(99, 4);
    }

    #[test]
    fn finds_grid_neighbors() {
        let mut grid = [[GridCell::Empty; GRID_WIDTH]; GRID_HEIGHT];
        assert_eq!(grid_neighbors(Tile(0, 0), &grid).as_slice(), &[]);
        // One neighbor
        grid[1][1] = GridCell::Hotel;
        assert_eq!(
            grid_neighbors(Tile(2, 1), &grid).as_slice(),
            &[(Tile(1, 1), GridCell::Hotel)]
        );
        // Two neighbors.
        grid[3][1] = GridCell::Chain1;
        assert_eq!(
            grid_neighbors(Tile(2, 1), &grid).as_slice(),
            &[
                (Tile(1, 1), GridCell::Hotel),
                (Tile(3, 1), GridCell::Chain1),
            ]
        );
    }

    fn default_chain_names() -> [String; MAX_NUM_CHAINS] {
        [
            "K".to_owned(),
            "L".to_owned(),
            "M".to_owned(),
            "N".to_owned(),
            "O".to_owned(),
            "P".to_owned(),
            "Q".to_owned(),
        ]
    }

    #[test]
    fn resolve_merger_rejects_odd_trade_and_overflow() {
        let mut board = BoardState {
            grid: [[GridCell::Empty; GRID_WIDTH]; GRID_HEIGHT],
            chain_sizes: [5, 3, 0, 0, 0, 0, 0],
            stock_market: [STOCKS_PER_CHAIN; MAX_NUM_CHAINS],
            chain_names: default_chain_names(),
        };
        board.stock_market[1] -= 4;
        let mut p0 = Player::new(6000, vec![]);
        p0.stocks[1] = 4;
        let p1 = Player::new(6000, vec![]);
        let mut game = GameState::from_parts(
            board,
            vec![p0, p1],
            TurnState {
                player: 0,
                phase: TurnPhase::ResolveMerger(0, vec![1], 0),
            },
            vec![],
        );

        // Odd trade amount must be rejected without mutating holdings.
        assert!(game.take_turn(TurnAction::ResolveMerger(0, 3)).is_err());
        assert_eq!(game.players[0].stocks[1], 4);
        assert_eq!(game.players[0].stocks[0], 0);

        // Overflowing sell + trade must be rejected cleanly.
        assert!(
            game.take_turn(TurnAction::ResolveMerger(usize::MAX, 2))
                .is_err()
        );
        assert_eq!(game.players[0].stocks[1], 4);
    }

    #[test]
    fn buy_stock_rejects_overflow() {
        let board = BoardState {
            grid: [[GridCell::Empty; GRID_WIDTH]; GRID_HEIGHT],
            chain_sizes: [2, 2, 0, 0, 0, 0, 0],
            stock_market: [STOCKS_PER_CHAIN; MAX_NUM_CHAINS],
            chain_names: default_chain_names(),
        };
        let mut game = GameState::from_parts(
            board,
            vec![Player::new(6000, vec![]), Player::new(6000, vec![])],
            TurnState {
                player: 0,
                phase: TurnPhase::BuyStock([STOCKS_PER_CHAIN, STOCKS_PER_CHAIN, 0, 0, 0, 0, 0]),
            },
            vec![],
        );

        assert!(
            game.take_turn(TurnAction::BuyStock([usize::MAX, 1, 0, 0, 0, 0, 0]))
                .is_err()
        );
    }

    #[test]
    fn pay_bonuses_no_shareholders() {
        let players = [Player::new(0, vec![]), Player::new(100, vec![])];
        assert_eq!(calculate_bonuses(3, 300, &players), vec![0, 0]);
        assert_eq!(calculate_bonuses(3, 300, &[]), Vec::<usize>::new());

        let mut single = [Player::new(0, vec![])];
        single[0].stocks[3] = 2;
        assert_eq!(calculate_bonuses(3, 300, &single), vec![4500]);
    }

    #[test]
    fn skipping_place_tile_does_not_grow_hand_past_limit() {
        // All 7 chains active (none safe), so tiles adjacent only to lone hotels
        // are TemporarilyUnplayable.
        let mut grid = [[GridCell::Empty; GRID_WIDTH]; GRID_HEIGHT];
        grid[0][0] = GridCell::Hotel;
        grid[0][4] = GridCell::Hotel;
        grid[0][8] = GridCell::Hotel;
        let board = BoardState {
            grid,
            chain_sizes: [2, 2, 2, 2, 2, 2, 2],
            stock_market: [STOCKS_PER_CHAIN; MAX_NUM_CHAINS],
            chain_names: default_chain_names(),
        };
        // Player 0 has 6 TemporarilyUnplayable tiles; Player 1 has a playable tile.
        let p0_tiles = vec![
            Tile(0, 1),
            Tile(1, 0),
            Tile(0, 3),
            Tile(0, 5),
            Tile(1, 4),
            Tile(0, 7),
        ];
        let p1_tiles = vec![Tile(8, 11)];
        let mut game = GameState::from_parts(
            board,
            vec![Player::new(6000, p0_tiles), Player::new(6000, p1_tiles)],
            TurnState {
                player: 0,
                phase: TurnPhase::BuyStock([STOCKS_PER_CHAIN; MAX_NUM_CHAINS]),
            },
            vec![Tile(8, 0), Tile(8, 2)],
        );

        assert_eq!(
            game.take_turn(TurnAction::BuyStock([0; MAX_NUM_CHAINS])),
            Ok(false)
        );
        assert_eq!(game.players[0].tiles.len(), HAND_SIZE);
        assert_eq!(game.turn_state.player, 1);
    }

    #[test]
    fn permanently_unplayable_tiles_in_hand_are_replaced() {
        let mut grid = [[GridCell::Empty; GRID_WIDTH]; GRID_HEIGHT];
        // Safe chain 0 at (0,0) and safe chain 1 at (0,2) -> (0,1) is PermanentlyUnplayable.
        grid[0][0] = GridCell::Chain0;
        grid[0][2] = GridCell::Chain1;
        let board = BoardState {
            grid,
            chain_sizes: [SAFE_CHAIN_SIZE, SAFE_CHAIN_SIZE, 2, 0, 0, 0, 0],
            stock_market: [STOCKS_PER_CHAIN; MAX_NUM_CHAINS],
            chain_names: default_chain_names(),
        };
        let p0 = Player::new(
            6000,
            vec![
                Tile(5, 5),
                Tile(5, 6),
                Tile(5, 7),
                Tile(5, 8),
                Tile(5, 9),
                Tile(5, 10),
            ],
        );
        let p1 = Player::new(6000, vec![Tile(0, 1)]);
        let mut game = GameState::from_parts(
            board,
            vec![p0, p1],
            TurnState {
                player: 0,
                phase: TurnPhase::BuyStock([
                    STOCKS_PER_CHAIN,
                    STOCKS_PER_CHAIN,
                    STOCKS_PER_CHAIN,
                    0,
                    0,
                    0,
                    0,
                ]),
            },
            vec![Tile(7, 7)],
        );

        assert_eq!(
            game.take_turn(TurnAction::BuyStock([0; MAX_NUM_CHAINS])),
            Ok(false)
        );
        // Player 1's dead tile (0,1) was discarded and replaced by (7,7).
        assert_eq!(game.turn_state.player, 1);
        assert!(matches!(game.turn_state.phase, TurnPhase::PlaceTile(ref v) if v == &[0]));
        assert_eq!(game.players[1].tiles, vec![Tile(7, 7)]);
    }

    #[test]
    fn stalemate_ends_game_cleanly() {
        let mut grid = [[GridCell::Empty; GRID_WIDTH]; GRID_HEIGHT];
        grid[0][0] = GridCell::Chain0;
        grid[0][2] = GridCell::Chain1;
        // Chain 2 is unsafe (size 2), so normal game-over is false,
        // yet no player has playable tiles and unclaimed_tiles is empty.
        let board = BoardState {
            grid,
            chain_sizes: [SAFE_CHAIN_SIZE, SAFE_CHAIN_SIZE, 2, 0, 0, 0, 0],
            stock_market: [STOCKS_PER_CHAIN; MAX_NUM_CHAINS],
            chain_names: default_chain_names(),
        };
        let mut p0 = Player::new(6000, vec![Tile(0, 1)]);
        p0.stocks[0] = 1;
        let p1 = Player::new(6000, vec![]);
        let mut game = GameState::from_parts(
            board,
            vec![p0, p1],
            TurnState {
                player: 0,
                phase: TurnPhase::BuyStock([
                    STOCKS_PER_CHAIN,
                    STOCKS_PER_CHAIN,
                    STOCKS_PER_CHAIN,
                    0,
                    0,
                    0,
                    0,
                ]),
            },
            vec![],
        );

        assert_eq!(
            game.take_turn(TurnAction::BuyStock([0; MAX_NUM_CHAINS])),
            Ok(false)
        );
        assert!(matches!(
            game.turn_state.phase,
            TurnPhase::DistributeBonuses(DUMMY_CHAIN_INDEX, _, _)
        ));
        // Accepting bonuses for all 3 active chains finishes the game.
        assert_eq!(game.take_turn(TurnAction::AcceptBonus), Ok(false));
        assert_eq!(game.take_turn(TurnAction::AcceptBonus), Ok(false));
        assert_eq!(game.take_turn(TurnAction::AcceptBonus), Ok(true));
        assert!(matches!(game.turn_state.phase, TurnPhase::GameOver(_)));
    }

    #[test]
    fn empty_market_skips_buy_stock_phase() {
        let mut grid = [[GridCell::Empty; GRID_WIDTH]; GRID_HEIGHT];
        grid[0][0] = GridCell::Chain0;
        grid[0][1] = GridCell::Chain0;
        let board = BoardState {
            grid,
            chain_sizes: [2, 0, 0, 0, 0, 0, 0],
            stock_market: [0, 25, 25, 25, 25, 25, 25],
            chain_names: default_chain_names(),
        };
        let mut game = GameState::from_parts(
            board,
            vec![
                Player::new(6000, vec![Tile(0, 2)]),
                Player::new(6000, vec![Tile(5, 5)]),
            ],
            TurnState {
                player: 0,
                phase: TurnPhase::PlaceTile(vec![0]),
            },
            vec![Tile(8, 8)],
        );

        assert_eq!(game.take_turn(TurnAction::PlaceTile(0)), Ok(false));
        assert_eq!(game.turn_state.player, 1);
        assert!(matches!(game.turn_state.phase, TurnPhase::PlaceTile(_)));
    }

    #[test]
    fn initial_draw_pile_not_biased_toward_adjacent_hotels() {
        use rand::SeedableRng;
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let mut adjacent_top_count = 0;
        let trials = 500;
        for _ in 0..trials {
            let game = GameState::new(6, &mut rng, default_chain_names());
            let top_tile = *game.unclaimed_tiles.last().unwrap();
            if game.board.num_neighbors(top_tile) > 0 {
                adjacent_top_count += 1;
            }
        }
        // Unbiased probability with 6 hotels on a 9x12 board is ~20-30%.
        // Before reshuffling rejected tiles, it was ~70%+.
        assert!(
            adjacent_top_count < trials / 2,
            "Top drawn tile was adjacent to an initial hotel {adjacent_top_count}/{trials} times"
        );
    }
}
