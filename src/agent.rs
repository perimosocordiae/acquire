use blau_api::AiLevel;
use rand::Rng;
use rand::seq::{IndexedRandom, IteratorRandom};

use crate::game::{
    BUY_LIMIT, GameState, MAX_NUM_CHAINS, SAFE_CHAIN_SIZE, SpatialMetrics, TileEffect, TurnAction,
    TurnPhase, calculate_bonuses_into, chain_stock_price, is_endgame_sizes,
};

const NUM_AGENTS: usize = 7;

pub trait Agent {
    fn choose_action(&self, game: &GameState) -> TurnAction;
}

pub fn create_agent(level: AiLevel) -> Box<dyn Agent + Send> {
    create_agent_by_index(level.to_index(NUM_AGENTS))
}

pub fn create_agent_by_index(difficulty: usize) -> Box<dyn Agent + Send> {
    // Ordered from weakest to strongest based on 2p/4p/6p round-robin Elo:
    match difficulty {
        // 0: Uniformly random legal moves.
        0 => Box::<RandomAgent>::default(),
        // 1: Casual cluster builder; ignores opponent stock counts.
        1 => Box::<BuilderAgent>::default(),
        // 2: Luxury Tier 3 empire builder & majority locker.
        2 => Box::<TycoonAgent>::default(),
        // 3: Cheap-chain merger chaser; holds & revives defunct shares.
        3 => Box::<SpeculatorAgent>::default(),
        // 4: Cash-rich value investor, minority sniper & merger arbitrageur.
        4 => Box::<BankerAgent>::default(),
        // 5: Cutthroat opponent-aware tactician with hand-board synergy.
        5 => Box::<SharkAgent>::default(),
        // 6+: Adaptive phase-aware relative-margin evaluator.
        _ => Box::<StrategistAgent>::default(),
    }
}

// ---------------------------------------------------------------------------
// Shared evaluation primitives (strictly public state + own hand, no peeking)
// ---------------------------------------------------------------------------

/// Price tier of a chain: 0 (cheap: +$0), 1 (medium: +$100), 2 (luxury: +$200).
fn chain_tier(chain_idx: usize) -> usize {
    match chain_idx {
        0..=1 => 0,
        2..=4 => 1,
        _ => 2,
    }
}

/// Rough game progress in `[0.0, 1.0]` based only on public board/deck-count info.
fn game_progress(game: &GameState) -> f64 {
    let sizes = game.board.chain_sizes();
    let max_size = *sizes.iter().max().unwrap_or(&0) as f64;
    let active = sizes.iter().filter(|&&s| s > 0).count();
    let safe = sizes.iter().filter(|&&s| s >= SAFE_CHAIN_SIZE).count();

    let tile_prog = 1.0 - (game.num_unclaimed_tiles() as f64 / 96.0).clamp(0.0, 1.0);
    let size_prog = (max_size / 41.0).clamp(0.0, 1.0);
    let safe_prog = if active > 0 {
        (safe as f64 / active as f64) * 0.85
    } else {
        0.0
    };
    tile_prog.max(size_prog).max(safe_prog)
}

/// Compute bonus payouts for a single chain using hypothetical share counts.
fn bonuses_with_delta(
    game: &GameState,
    chain_idx: usize,
    stock_price: usize,
    player_idx: usize,
    delta_shares: usize,
) -> Vec<usize> {
    let n = game.players.len();
    let mut counts = vec![0; n];
    for (i, p) in game.players.iter().enumerate() {
        counts[i] = p.stocks[chain_idx];
    }
    counts[player_idx] += delta_shares;
    let mut bonuses = vec![0; n];
    calculate_bonuses_into(&counts, stock_price, &mut bonuses);
    bonuses
}

/// Relative margin of `me` versus the strongest opponent in `values`.
fn margin_vs_best_opponent(values: &[usize], me: usize) -> f64 {
    let my_val = values[me] as f64;
    let best_opp = values
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != me)
        .map(|(_, &v)| v)
        .max()
        .unwrap_or(0) as f64;
    my_val - best_opp
}

/// Projected liquidation value (cash + active stock value + all active chain bonuses)
/// for every player given hypothetical chain sizes.
fn projected_values(game: &GameState, sizes: &[usize; MAX_NUM_CHAINS]) -> Vec<usize> {
    let n = game.players.len();
    let mut values: Vec<usize> = game.players.iter().map(|p| p.cash).collect();
    let mut counts = vec![0; n];
    let mut bonuses = vec![0; n];
    for (c, &size) in sizes.iter().enumerate() {
        if size == 0 {
            continue;
        }
        let price = chain_stock_price(c, size);
        for (i, p) in game.players.iter().enumerate() {
            counts[i] = p.stocks[c];
            values[i] += p.stocks[c] * price;
        }
        calculate_bonuses_into(&counts, price, &mut bonuses);
        for i in 0..n {
            values[i] += bonuses[i];
        }
    }
    values
}

/// Summary of `me`'s share position relative to opponents in a single chain.
struct ChainPosition {
    my_shares: usize,
    opp_best: usize,
    opp_second: usize,
    market: usize,
    price: usize,
    size: usize,
}

impl ChainPosition {
    fn analyze(game: &GameState, me: usize, chain: usize) -> Self {
        let my_shares = game.players[me].stocks[chain];
        let mut opp_best = 0;
        let mut opp_second = 0;
        for (i, p) in game.players.iter().enumerate() {
            if i == me {
                continue;
            }
            let s = p.stocks[chain];
            if s > opp_best {
                opp_second = opp_best;
                opp_best = s;
            } else if s > opp_second {
                opp_second = s;
            }
        }
        Self {
            my_shares,
            opp_best,
            opp_second,
            market: game.market_shares(chain),
            price: game.stock_price(chain),
            size: game.board.chain_sizes()[chain],
        }
    }

    fn is_safe(&self) -> bool {
        self.size >= SAFE_CHAIN_SIZE
    }

    fn is_locked_majority(&self, shares: usize) -> bool {
        shares > self.opp_best + self.market
    }

    fn opp_locked_majority(&self, shares: usize) -> bool {
        self.opp_best > shares + self.market
    }

    fn opp_locked_second(&self, shares: usize) -> bool {
        self.opp_second > shares + self.market
    }
}

/// Per-chain synergy computed solely from `me`'s own tiles in hand.
struct HandSynergy {
    /// Positive if my hand can trigger a merger where chain `c` is a loser (cash-out bonus soon!).
    merge_loser: [f64; MAX_NUM_CHAINS],
    /// Positive if my hand can grow chain `c` (especially crossing a price tier or becoming safe).
    grow: [f64; MAX_NUM_CHAINS],
    /// True if my hand contains at least one tile that can found a new chain.
    can_found: bool,
}

fn analyze_hand_synergy(game: &GameState, me: usize) -> HandSynergy {
    let mut syn = HandSynergy {
        merge_loser: [0.0; MAX_NUM_CHAINS],
        grow: [0.0; MAX_NUM_CHAINS],
        can_found: false,
    };
    let sizes = game.board.chain_sizes();
    for &tile in &game.players[me].tiles {
        match game.board.tile_effect(tile) {
            TileEffect::LoneHotel => {}
            TileEffect::CreateChain { .. } => {
                syn.can_found = true;
            }
            TileEffect::GrowChain {
                chain, new_size, ..
            } => {
                let old_price = chain_stock_price(chain, sizes[chain]);
                let new_price = chain_stock_price(chain, new_size);
                let bump = (new_price.saturating_sub(old_price)) as f64 / 100.0;
                let safe_bonus = if sizes[chain] < SAFE_CHAIN_SIZE && new_size >= SAFE_CHAIN_SIZE {
                    1.0
                } else {
                    0.0
                };
                syn.grow[chain] += 0.5 + bump + safe_bonus;
            }
            TileEffect::MergeChains {
                winners, chains, ..
            } => {
                // Ignore permanently unplayable double-safe merges.
                let num_safe = chains
                    .iter()
                    .filter(|&&c| sizes[c] >= SAFE_CHAIN_SIZE)
                    .count();
                if num_safe > 1 {
                    continue;
                }
                for &c in &chains {
                    if winners.len() > 1 || c != winners[0] {
                        syn.merge_loser[c] += 1.0;
                    }
                }
            }
        }
    }
    syn
}

/// Enumerate every legal `[usize; MAX_NUM_CHAINS]` buy order of 0..=BUY_LIMIT shares
/// that satisfies availability and cash, and return the one maximizing `score_fn`.
fn best_buy_order<F>(
    game: &GameState,
    buyable: &[usize; MAX_NUM_CHAINS],
    cash: usize,
    mut score_fn: F,
) -> [usize; MAX_NUM_CHAINS]
where
    F: FnMut(&[usize; MAX_NUM_CHAINS], usize) -> f64,
{
    let mut active_chains = [0usize; MAX_NUM_CHAINS];
    let mut prices = [0usize; MAX_NUM_CHAINS];
    let mut num_active = 0;
    for (c, &avail) in buyable.iter().enumerate() {
        let price = game.stock_price(c);
        if avail > 0 && price > 0 && price <= cash {
            active_chains[num_active] = c;
            prices[num_active] = price;
            num_active += 1;
        }
    }

    let mut best_order = [0; MAX_NUM_CHAINS];
    let mut best_score = score_fn(&best_order, 0);

    let mut order = [0; MAX_NUM_CHAINS];
    #[allow(clippy::too_many_arguments)]
    fn dfs<F: FnMut(&[usize; MAX_NUM_CHAINS], usize) -> f64>(
        start: usize,
        left: usize,
        cost: usize,
        cash: usize,
        active: &[usize],
        prices: &[usize],
        buyable: &[usize; MAX_NUM_CHAINS],
        order: &mut [usize; MAX_NUM_CHAINS],
        best_order: &mut [usize; MAX_NUM_CHAINS],
        best_score: &mut f64,
        score_fn: &mut F,
    ) {
        if left == 0 {
            return;
        }
        for i in start..active.len() {
            let c = active[i];
            let price = prices[i];
            if order[c] < buyable[c] && cost + price <= cash {
                order[c] += 1;
                let new_cost = cost + price;
                let score = score_fn(order, new_cost);
                if score > *best_score {
                    *best_score = score;
                    *best_order = *order;
                }
                dfs(
                    i,
                    left - 1,
                    new_cost,
                    cash,
                    active,
                    prices,
                    buyable,
                    order,
                    best_order,
                    best_score,
                    score_fn,
                );
                order[c] -= 1;
            }
        }
    }

    dfs(
        0,
        BUY_LIMIT,
        0,
        cash,
        &active_chains[..num_active],
        &prices[..num_active],
        buyable,
        &mut order,
        &mut best_order,
        &mut best_score,
        &mut score_fn,
    );
    best_order
}

/// Enumerate every legal `(sell, trade)` disposal of `loser_shares` and pick the best.
fn best_merger_disposal<F>(
    loser_shares: usize,
    winner_market: usize,
    mut score_fn: F,
) -> (usize, usize)
where
    F: FnMut(usize, usize, usize) -> f64,
{
    if loser_shares == 0 {
        return (0, 0);
    }
    let max_trade = (loser_shares.min(winner_market * 2) / 2) * 2;
    let mut best = (loser_shares, 0);
    let mut best_score = f64::NEG_INFINITY;
    for trade in (0..=max_trade).step_by(2) {
        let remaining = loser_shares - trade;
        for sell in 0..=remaining {
            let keep = remaining - sell;
            let score = score_fn(sell, trade, keep);
            if score > best_score {
                best_score = score;
                best = (sell, trade);
            }
        }
    }
    best
}

/// Bonus swing (self gain + `opp_weight` * reduction in best opponent's bonus) when `me` adds `extra` shares.
fn relative_bonus_swing(
    game: &GameState,
    me: usize,
    chain: usize,
    price: usize,
    extra: usize,
    opp_weight: f64,
) -> f64 {
    if extra == 0 || price == 0 {
        return 0.0;
    }
    let before = bonuses_with_delta(game, chain, price, me, 0);
    let after = bonuses_with_delta(game, chain, price, me, extra);
    let my_delta = after[me] as f64 - before[me] as f64;
    let opp_before = before
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != me)
        .map(|(_, &v)| v)
        .max()
        .unwrap_or(0) as f64;
    let opp_after = after
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != me)
        .map(|(_, &v)| v)
        .max()
        .unwrap_or(0) as f64;
    my_delta + opp_weight * (opp_before - opp_after)
}

/// Expected post-merger score for `me` if `winner` absorbs all other chains in `merging_chains`.
fn eval_merger_winner(
    game: &GameState,
    me: usize,
    winner: usize,
    merging_chains: &[usize],
    added_hotels: usize,
    opp_weight: f64,
) -> f64 {
    let sizes = game.board.chain_sizes();
    let mut winner_new_size = sizes[winner] + added_hotels;
    let mut my_gain = 0.0;
    let mut opp_gains = vec![0.0; game.players.len()];

    for &c in merging_chains {
        if c == winner {
            continue;
        }
        winner_new_size += sizes[c];
        let loser_price = chain_stock_price(c, sizes[c]);
        let bonuses = bonuses_with_delta(game, c, loser_price, me, 0);
        for (i, &b) in bonuses.iter().enumerate() {
            if i == me {
                my_gain += b as f64;
            } else {
                opp_gains[i] += b as f64;
            }
        }
    }

    let winner_old_price = chain_stock_price(winner, sizes[winner]);
    let winner_new_price = chain_stock_price(winner, winner_new_size);
    let price_diff = winner_new_price as f64 - winner_old_price as f64;

    // Account for appreciation of existing winner shares + arbitrage value of trading loser shares.
    for (i, p) in game.players.iter().enumerate() {
        let delta = p.stocks[winner] as f64 * price_diff;
        if i == me {
            my_gain += delta;
        } else {
            opp_gains[i] += delta;
        }
    }

    // Add value from being able to trade defunct shares at 2:1 when advantageous.
    let mut avail_market = game.market_shares(winner);
    for &c in merging_chains {
        if c == winner {
            continue;
        }
        let loser_price = chain_stock_price(c, sizes[c]);
        let my_loser = game.players[me].stocks[c];
        if winner_new_price > 2 * loser_price && avail_market > 0 {
            let tradable_pairs = (my_loser / 2).min(avail_market);
            my_gain += tradable_pairs as f64 * (winner_new_price - 2 * loser_price) as f64;
            avail_market -= tradable_pairs;
        }
    }

    // Factor in projected endgame bonus shift in the enlarged winner chain.
    let winner_bonuses_after = bonuses_with_delta(game, winner, winner_new_price, me, 0);
    let winner_bonuses_before = bonuses_with_delta(game, winner, winner_old_price, me, 0);
    let bonus_weight = if winner_new_size >= SAFE_CHAIN_SIZE {
        0.75
    } else {
        0.35
    };
    my_gain += bonus_weight * (winner_bonuses_after[me] as f64 - winner_bonuses_before[me] as f64);
    for (i, og) in opp_gains.iter_mut().enumerate() {
        if i != me {
            *og +=
                bonus_weight * (winner_bonuses_after[i] as f64 - winner_bonuses_before[i] as f64);
        }
    }

    let max_opp_gain = opp_gains
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != me)
        .map(|(_, &v)| v)
        .fold(0.0_f64, f64::max);

    my_gain - opp_weight * max_opp_gain
}

/// Per-opponent threat weights based on overall projected net worth.
/// The leading rival gets weight `1.0`; players far behind are discounted (floor `0.35`).
fn opponent_threat_weights(game: &GameState, me: usize) -> Vec<f64> {
    let n = game.players.len();
    if n <= 2 {
        return vec![1.0; n];
    }
    let vals = projected_values(game, game.board.chain_sizes());
    let max_opp = vals
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != me)
        .map(|(_, &v)| v)
        .max()
        .unwrap_or(0) as f64;
    (0..n)
        .map(|i| {
            if i == me {
                0.0
            } else {
                let gap = (max_opp - vals[i] as f64).max(0.0);
                (1.0 / (1.0 + gap / 8000.0)).max(0.35)
            }
        })
        .collect()
}

/// Leader-weighted bonus swing when `me` changes share count in `chain` from `base_shares`
/// to `base_shares + extra` (using arbitrary `stock_price` and `opp_weights`).
fn weighted_bonus_swing(
    game: &GameState,
    me: usize,
    chain: usize,
    stock_price: usize,
    base_my_shares: usize,
    extra: usize,
    opp_weights: &[f64],
) -> f64 {
    if extra == 0 || stock_price == 0 {
        return 0.0;
    }
    let n = game.players.len();
    let mut counts = vec![0; n];
    for (i, p) in game.players.iter().enumerate() {
        counts[i] = p.stocks[chain];
    }
    counts[me] = base_my_shares;
    let mut before = vec![0; n];
    calculate_bonuses_into(&counts, stock_price, &mut before);

    counts[me] = base_my_shares + extra;
    let mut after = vec![0; n];
    calculate_bonuses_into(&counts, stock_price, &mut after);

    let my_delta = after[me] as f64 - before[me] as f64;
    let max_opp_before = before
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != me)
        .map(|(i, &v)| opp_weights[i] * v as f64)
        .fold(0.0_f64, f64::max);
    let max_opp_after = after
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != me)
        .map(|(i, &v)| opp_weights[i] * v as f64)
        .fold(0.0_f64, f64::max);
    let sum_opp_delta: f64 = (0..n)
        .filter(|&i| i != me)
        .map(|i| opp_weights[i] * (before[i] as f64 - after[i] as f64))
        .sum();
    let denom = ((n - 1) as f64).max(1.0);
    my_delta + 0.75 * (max_opp_before - max_opp_after) + 0.25 * (sum_opp_delta / denom)
}

/// Leader-weighted merger evaluation: weights each opponent by overall game threat
/// (`opp_weights`) and also returns `me`'s immediate cash bonus.
fn eval_merger_winner_weighted(
    game: &GameState,
    me: usize,
    winner: usize,
    merging_chains: &[usize],
    added_hotels: usize,
    opp_weights: &[f64],
) -> (f64, usize) {
    let sizes = game.board.chain_sizes();
    let mut winner_new_size = sizes[winner] + added_hotels;
    let mut my_gain = 0.0;
    let mut my_cash_bonus = 0usize;
    let mut opp_gains = vec![0.0; game.players.len()];

    for &c in merging_chains {
        if c == winner {
            continue;
        }
        winner_new_size += sizes[c];
        let loser_price = chain_stock_price(c, sizes[c]);
        let bonuses = bonuses_with_delta(game, c, loser_price, me, 0);
        for (i, &b) in bonuses.iter().enumerate() {
            if i == me {
                my_gain += b as f64;
                my_cash_bonus += b;
            } else {
                opp_gains[i] += b as f64;
            }
        }
    }

    let winner_old_price = chain_stock_price(winner, sizes[winner]);
    let winner_new_price = chain_stock_price(winner, winner_new_size);
    let price_diff = winner_new_price as f64 - winner_old_price as f64;

    for (i, p) in game.players.iter().enumerate() {
        let delta = p.stocks[winner] as f64 * price_diff;
        if i == me {
            my_gain += delta;
        } else {
            opp_gains[i] += delta;
        }
    }

    let mut avail_market = game.market_shares(winner);
    for &c in merging_chains {
        if c == winner {
            continue;
        }
        let loser_price = chain_stock_price(c, sizes[c]);
        let my_loser = game.players[me].stocks[c];
        if winner_new_price > 2 * loser_price && avail_market > 0 {
            let tradable_pairs = (my_loser / 2).min(avail_market);
            my_gain += tradable_pairs as f64 * (winner_new_price - 2 * loser_price) as f64;
            avail_market -= tradable_pairs;
        }
    }

    let winner_bonuses_after = bonuses_with_delta(game, winner, winner_new_price, me, 0);
    let winner_bonuses_before = bonuses_with_delta(game, winner, winner_old_price, me, 0);
    let bonus_weight = if winner_new_size >= SAFE_CHAIN_SIZE {
        0.80
    } else {
        0.35
    };
    my_gain += bonus_weight * (winner_bonuses_after[me] as f64 - winner_bonuses_before[me] as f64);
    for (i, og) in opp_gains.iter_mut().enumerate() {
        if i != me {
            *og +=
                bonus_weight * (winner_bonuses_after[i] as f64 - winner_bonuses_before[i] as f64);
        }
    }

    let max_weighted_opp = opp_gains
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != me)
        .map(|(i, &v)| opp_weights[i] * v)
        .fold(0.0_f64, f64::max);

    (my_gain - max_weighted_opp, my_cash_bonus)
}

/// Evaluate the endgame impact if a tile results in `next_sizes`.
fn endgame_score_adjustment(
    game: &GameState,
    me: usize,
    next_sizes: &[usize; MAX_NUM_CHAINS],
) -> f64 {
    if !is_endgame_sizes(next_sizes) {
        return 0.0;
    }
    let vals = projected_values(game, next_sizes);
    let margin = margin_vs_best_opponent(&vals, me);
    if margin > 0.0 {
        // Winning immediately is the best possible move.
        50_000.0 + margin
    } else {
        // Triggering a loss is terrible; prefer less-bad margins if forced.
        -50_000.0 + margin
    }
}

/// Pick the element of `items` maximizing `score_fn`.
fn pick_best<F>(items: &[usize], mut score_fn: F) -> usize
where
    F: FnMut(usize) -> f64,
{
    let mut best = items[0];
    let mut best_score = f64::NEG_INFINITY;
    for &item in items {
        let s = score_fn(item);
        if s > best_score {
            best_score = s;
            best = item;
        }
    }
    best
}

// ---------------------------------------------------------------------------
// 1. RandomAgent — Chaotic baseline (uniformly random legal actions)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RandomAgent;
impl Agent for RandomAgent {
    fn choose_action(&self, game: &GameState) -> TurnAction {
        let mut rng = rand::rng();
        match &game.turn_state.phase {
            TurnPhase::PlaceTile(tile_inds) => {
                let tile_idx = tile_inds.choose(&mut rng).unwrap();
                TurnAction::PlaceTile(*tile_idx)
            }
            TurnPhase::CreateChain(_, chain_inds) => {
                let chain_idx = chain_inds.choose(&mut rng).unwrap();
                TurnAction::CreateChain(*chain_idx)
            }
            TurnPhase::PickWinningChain(choices, _) => {
                let chain_idx = choices.choose(&mut rng).unwrap();
                TurnAction::PickWinningChain(*chain_idx)
            }
            TurnPhase::DistributeBonuses(_, _, _) => TurnAction::AcceptBonus,
            TurnPhase::ResolveMerger(winner_idx, loser_inds, player_idx) => {
                let loser_idx = loser_inds[0];
                let loser_shares = game.players[*player_idx].stocks[loser_idx];
                let available_winner_shares = game.market_shares(*winner_idx);
                let max_trade_shares = (loser_shares.min(available_winner_shares * 2) / 2) * 2;
                let num_traded = (0..=max_trade_shares)
                    .step_by(2)
                    .choose(&mut rng)
                    .unwrap_or(0);
                let num_sold = rng.random_range(0..=(loser_shares - num_traded));
                TurnAction::ResolveMerger(num_sold, num_traded)
            }
            TurnPhase::BuyStock(buyable_amounts) => {
                let my_cash = game.players[game.turn_state.player].cash;
                let mut buyable_shares = [0; MAX_NUM_CHAINS * BUY_LIMIT];
                let mut num_buyable = 0;
                for (i, &amount) in buyable_amounts.iter().enumerate() {
                    let price = game.stock_price(i);
                    if amount > 0 && price <= my_cash {
                        let max_shares = (my_cash / price).min(BUY_LIMIT).min(amount);
                        buyable_shares[num_buyable..num_buyable + max_shares].fill(i);
                        num_buyable += max_shares;
                    }
                }
                let mut buy_order = [0; MAX_NUM_CHAINS];
                let mut buy_price = 0;
                for &chain_idx in buyable_shares[..num_buyable].choose_multiple(&mut rng, BUY_LIMIT)
                {
                    let price = game.stock_price(chain_idx);
                    if buy_price + price <= my_cash {
                        buy_price += price;
                        buy_order[chain_idx] += 1;
                    }
                }
                TurnAction::BuyStock(buy_order)
            }
            TurnPhase::GameOver(_) => TurnAction::PlaceTile(0),
        }
    }
}

// ---------------------------------------------------------------------------
// 2. BuilderAgent — Casual cluster builder (ignores opponent holdings)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct BuilderAgent;
impl Agent for BuilderAgent {
    fn choose_action(&self, game: &GameState) -> TurnAction {
        let me = game.current_player();
        match &game.turn_state.phase {
            TurnPhase::PlaceTile(tile_inds) => {
                let my_tiles = &game.players[me].tiles;
                let best = pick_best(tile_inds, |idx| {
                    let tile = my_tiles[idx];
                    let neighbors = game.board.num_neighbors(tile) as f64;
                    match game.board.tile_effect(tile) {
                        TileEffect::LoneHotel => 0.0,
                        TileEffect::CreateChain { initial_size } => 15.0 + initial_size as f64,
                        TileEffect::GrowChain { chain, added, .. } => {
                            10.0 + neighbors * 2.0
                                + added as f64
                                + game.players[me].stocks[chain] as f64 * 0.5
                        }
                        TileEffect::MergeChains {
                            winners, chains, ..
                        } => {
                            // Avoid triggering mergers when holding 0 shares in all losing chains.
                            let my_loser_shares: usize = chains
                                .iter()
                                .filter(|&&c| winners.len() > 1 || c != winners[0])
                                .map(|&c| game.players[me].stocks[c])
                                .sum();
                            if my_loser_shares == 0 {
                                -50.0
                            } else {
                                12.0 + neighbors * 2.0 + my_loser_shares as f64 * 4.0
                            }
                        }
                    }
                });
                TurnAction::PlaceTile(best)
            }
            TurnPhase::CreateChain(_, chain_inds) => {
                let my_stocks = &game.players[me].stocks;
                let best = pick_best(chain_inds, |c| {
                    my_stocks[c] as f64 * 100.0 + chain_tier(c) as f64
                });
                TurnAction::CreateChain(best)
            }
            TurnPhase::PickWinningChain(choices, _) => {
                let my_stocks = &game.players[me].stocks;
                let best = pick_best(choices, |c| {
                    my_stocks[c] as f64 * 100.0 + chain_tier(c) as f64
                });
                TurnAction::PickWinningChain(best)
            }
            TurnPhase::DistributeBonuses(_, _, _) => TurnAction::AcceptBonus,
            TurnPhase::ResolveMerger(winner_idx, loser_inds, player_idx) => {
                // Trades into the surviving chain when it's at least decent value;
                // avoids throwing away huge cash on terrible trades.
                let loser_idx = loser_inds[0];
                let loser_shares = game.players[*player_idx].stocks[loser_idx];
                let loser_price = game.stock_price(loser_idx);
                let winner_price = game.stock_price(*winner_idx);
                if winner_price * 2 >= loser_price * 3 {
                    let max_trade = (loser_shares.min(game.market_shares(*winner_idx) * 2) / 2) * 2;
                    TurnAction::ResolveMerger(loser_shares - max_trade, max_trade)
                } else {
                    TurnAction::ResolveMerger(loser_shares, 0)
                }
            }
            TurnPhase::BuyStock(buyable) => {
                // Buys shares in the largest active chains it holds (up to ~6 shares per chain
                // so it doesn't hoard 20+ shares of one chain), oblivious to opponent holdings.
                let mut cash = game.players[me].cash;
                let mut avail = *buyable;
                let mut order = [0; MAX_NUM_CHAINS];
                let sizes = game.board.chain_sizes();
                for _ in 0..BUY_LIMIT {
                    let best_chain = (0..MAX_NUM_CHAINS)
                        .filter(|&c| avail[c] > 0 && game.stock_price(c) <= cash)
                        .max_by_key(|&c| {
                            let held = game.players[me].stocks[c] + order[c];
                            let wants_more = held < 6;
                            let started = held > 0 && held < 6;
                            (wants_more, started, sizes[c], chain_tier(c))
                        });
                    let Some(c) = best_chain else {
                        break;
                    };
                    cash -= game.stock_price(c);
                    avail[c] -= 1;
                    order[c] += 1;
                }
                TurnAction::BuyStock(order)
            }
            TurnPhase::GameOver(_) => TurnAction::PlaceTile(0),
        }
    }
}

// ---------------------------------------------------------------------------
// 3. SpeculatorAgent — Cheap chains, frequent mergers, keeps defunct shares
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SpeculatorAgent;
impl Agent for SpeculatorAgent {
    fn choose_action(&self, game: &GameState) -> TurnAction {
        let me = game.current_player();
        let progress = game_progress(game);
        match &game.turn_state.phase {
            TurnPhase::PlaceTile(tile_inds) => {
                let my_tiles = &game.players[me].tiles;
                let sizes = game.board.chain_sizes();
                let best = pick_best(tile_inds, |idx| {
                    let tile = my_tiles[idx];
                    match game.board.tile_effect(tile) {
                        TileEffect::LoneHotel => 10.0,
                        TileEffect::CreateChain { initial_size } => {
                            // Loves founding, especially if it holds dormant shares!
                            let best_dormant = (0..MAX_NUM_CHAINS)
                                .filter(|&c| sizes[c] == 0)
                                .map(|c| game.players[me].stocks[c])
                                .max()
                                .unwrap_or(0);
                            600.0 + best_dormant as f64 * 400.0 + initial_size as f64 * 30.0
                        }
                        TileEffect::GrowChain {
                            chain, new_size, ..
                        } => {
                            let mut next = *sizes;
                            next[chain] = new_size;
                            let eg = endgame_score_adjustment(game, me, &next) * 0.5;
                            // Prefers growing small chains it holds shares in.
                            let my_s = game.players[me].stocks[chain] as f64;
                            let small_pref = (12usize.saturating_sub(sizes[chain])) as f64 * 25.0;
                            eg + my_s * 50.0 + small_pref
                        }
                        TileEffect::MergeChains {
                            winners,
                            chains,
                            added_hotels,
                        } => {
                            // Loves triggering mergers, especially when holding shares in a loser!
                            let mut best_m = f64::NEG_INFINITY;
                            for &w in &winners {
                                let mut next = *sizes;
                                let mut w_size = sizes[w] + added_hotels;
                                let mut my_loser_shares = 0;
                                for &c in &chains {
                                    if c != w {
                                        w_size += sizes[c];
                                        next[c] = 0;
                                        my_loser_shares += game.players[me].stocks[c];
                                    }
                                }
                                next[w] = w_size;
                                let eg = endgame_score_adjustment(game, me, &next) * 0.5;
                                let base =
                                    eval_merger_winner(game, me, w, &chains, added_hotels, 0.1);
                                best_m =
                                    best_m.max(450.0 + my_loser_shares as f64 * 140.0 + base + eg);
                            }
                            best_m
                        }
                    }
                });
                TurnAction::PlaceTile(best)
            }
            TurnPhase::CreateChain(_, chain_inds) => {
                // Re-found chains with dormant shares first; otherwise prefer cheap Tier 1/2 chains!
                let my_stocks = &game.players[me].stocks;
                let best = pick_best(chain_inds, |c| {
                    my_stocks[c] as f64 * 1000.0 + (2 - chain_tier(c)) as f64 * 100.0
                });
                TurnAction::CreateChain(best)
            }
            TurnPhase::PickWinningChain(choices, merging_chains) => {
                if choices.len() == 1 {
                    return TurnAction::PickWinningChain(choices[0]);
                }
                // Prefers killing the chain where it holds the most shares to cash out now.
                let best = pick_best(choices, |w| {
                    let mut loser_bonus_score = 0.0;
                    for &c in merging_chains {
                        if c != w {
                            let b = bonuses_with_delta(game, c, game.stock_price(c), me, 0);
                            loser_bonus_score += b[me] as f64;
                        }
                    }
                    loser_bonus_score + (2 - chain_tier(w)) as f64 * 50.0
                });
                TurnAction::PickWinningChain(best)
            }
            TurnPhase::DistributeBonuses(_, _, _) => TurnAction::AcceptBonus,
            TurnPhase::ResolveMerger(winner_idx, loser_inds, player_idx) => {
                let me = *player_idx;
                let loser_idx = loser_inds[0];
                let loser_shares = game.players[me].stocks[loser_idx];
                if loser_shares == 0 {
                    return TurnAction::ResolveMerger(0, 0);
                }
                let loser_price = game.stock_price(loser_idx) as f64;
                let winner_price = game.stock_price(*winner_idx) as f64;
                let syn = analyze_hand_synergy(game, me);
                // Early/mid game: enthusiastically keeps defunct shares hoping to re-found them.
                let keep_val = if progress < 0.72 {
                    let tier_bonus = (2 - chain_tier(loser_idx)) as f64 * 80.0;
                    let found_bonus = if syn.can_found { 220.0 } else { 0.0 };
                    (loser_price * (1.35 - progress) + tier_bonus + found_bonus).max(0.0)
                } else {
                    0.0
                };
                let (sell, trade) = best_merger_disposal(
                    loser_shares,
                    game.market_shares(*winner_idx),
                    |sell, trade, keep| {
                        let cash_val = sell as f64 * loser_price * 1.05;
                        let trade_val = (trade / 2) as f64 * winner_price * 1.02;
                        // Diminishing return past ~5 kept shares so it still raises some cash.
                        let kept_eff = keep.min(5) as f64 + (keep.saturating_sub(5) as f64) * 0.4;
                        cash_val + trade_val + kept_eff * keep_val
                    },
                );
                TurnAction::ResolveMerger(sell, trade)
            }
            TurnPhase::BuyStock(buyable) => {
                let cash = game.players[me].cash;
                let sizes = game.board.chain_sizes();
                let order = best_buy_order(game, buyable, cash, |order, cost| {
                    let mut score = 0.0;
                    for (c, &qty) in order.iter().enumerate() {
                        if qty == 0 {
                            continue;
                        }
                        let price = game.stock_price(c) as f64;
                        let pos = ChainPosition::analyze(game, me, c);
                        let bonus_gain = relative_bonus_swing(game, me, c, pos.price, qty, 0.05);
                        // High bonus-to-cost ROI preference: loves cheap unsafe chains!
                        let cheap_mult = if !pos.is_safe() {
                            (1000.0 / price.max(200.0)).min(3.5)
                        } else {
                            0.8
                        };
                        let build_val = qty as f64 * 120.0 * cheap_mult;
                        let small_bonus = if sizes[c] <= 5 {
                            qty as f64 * 110.0
                        } else {
                            0.0
                        };
                        score += bonus_gain * 0.55 + build_val + small_bonus;
                    }
                    // Low cash reserve (~$400 early) — aggressive spender.
                    let rem_cash = (cash - cost) as f64;
                    let reserve = 400.0 * (1.0 - progress);
                    if rem_cash < reserve {
                        score -= (reserve - rem_cash) * 0.4;
                    }
                    score - cost as f64 * 0.15
                });
                TurnAction::BuyStock(order)
            }
            TurnPhase::GameOver(_) => TurnAction::PlaceTile(0),
        }
    }
}

// ---------------------------------------------------------------------------
// 4. BankerAgent — Cash-rich value investor, minority sniper, arbitrageur
// ---------------------------------------------------------------------------

#[derive(Default)]
struct BankerAgent;
impl Agent for BankerAgent {
    fn choose_action(&self, game: &GameState) -> TurnAction {
        let me = game.current_player();
        let progress = game_progress(game);
        match &game.turn_state.phase {
            TurnPhase::PlaceTile(tile_inds) => {
                let my_tiles = &game.players[me].tiles;
                let sizes = game.board.chain_sizes();
                let best = pick_best(tile_inds, |idx| {
                    let tile = my_tiles[idx];
                    match game.board.tile_effect(tile) {
                        TileEffect::LoneHotel => 50.0,
                        TileEffect::CreateChain { initial_size } => {
                            // Free founder's share = pure value!
                            let best_free = (0..MAX_NUM_CHAINS)
                                .filter(|&c| sizes[c] == 0)
                                .map(|c| {
                                    let p = chain_stock_price(c, initial_size);
                                    p + game.players[me].stocks[c] * p
                                })
                                .max()
                                .unwrap_or(0);
                            best_free as f64 * 1.3
                        }
                        TileEffect::GrowChain {
                            chain, new_size, ..
                        } => {
                            let mut next = *sizes;
                            next[chain] = new_size;
                            let eg = endgame_score_adjustment(game, me, &next);
                            let old_p = chain_stock_price(chain, sizes[chain]) as f64;
                            let new_p = chain_stock_price(chain, new_size) as f64;
                            let my_gain = game.players[me].stocks[chain] as f64 * (new_p - old_p);
                            let pos = ChainPosition::analyze(game, me, chain);
                            let opp_gain = pos.opp_best as f64 * (new_p - old_p);
                            eg + my_gain - 0.5 * opp_gain
                        }
                        TileEffect::MergeChains {
                            winners,
                            chains,
                            added_hotels,
                        } => {
                            let mut best_m = f64::NEG_INFINITY;
                            for &w in &winners {
                                let mut next = *sizes;
                                let mut w_size = sizes[w] + added_hotels;
                                for &c in &chains {
                                    if c != w {
                                        w_size += sizes[c];
                                        next[c] = 0;
                                    }
                                }
                                next[w] = w_size;
                                let eg = endgame_score_adjustment(game, me, &next);
                                let val =
                                    eval_merger_winner(game, me, w, &chains, added_hotels, 0.7);
                                best_m = best_m.max(val + eg);
                            }
                            best_m
                        }
                    }
                });
                TurnAction::PlaceTile(best)
            }
            TurnPhase::CreateChain(_, chain_inds) => {
                // Maximize immediate founder's share + dormant share reactivation value.
                let best = pick_best(chain_inds, |c| {
                    let my_dormant = game.players[me].stocks[c] as f64;
                    let tier_val = chain_tier(c) as f64 * 100.0;
                    my_dormant * 500.0 + tier_val
                });
                TurnAction::CreateChain(best)
            }
            TurnPhase::PickWinningChain(choices, merging_chains) => {
                if choices.len() == 1 {
                    return TurnAction::PickWinningChain(choices[0]);
                }
                let best = pick_best(choices, |w| {
                    eval_merger_winner(game, me, w, merging_chains, 1, 0.5)
                });
                TurnAction::PickWinningChain(best)
            }
            TurnPhase::DistributeBonuses(_, _, _) => TurnAction::AcceptBonus,
            TurnPhase::ResolveMerger(winner_idx, loser_inds, player_idx) => {
                // Strict arbitrage: trade only if 2:1 trade beats cash value or flips a major bonus.
                let me = *player_idx;
                let loser_idx = loser_inds[0];
                let loser_shares = game.players[me].stocks[loser_idx];
                if loser_shares == 0 {
                    return TurnAction::ResolveMerger(0, 0);
                }
                let loser_price = game.stock_price(loser_idx) as f64;
                let winner_price = game.stock_price(*winner_idx);
                let cash_mult = 1.25 - 0.25 * progress;
                let (sell, trade) = best_merger_disposal(
                    loser_shares,
                    game.market_shares(*winner_idx),
                    |sell, trade, keep| {
                        // Banker never gambles on keeping defunct shares.
                        if keep > 0 {
                            return -1e9;
                        }
                        let traded = trade / 2;
                        let cash_val = sell as f64 * loser_price * cash_mult;
                        let stock_val = traded as f64 * winner_price as f64;
                        let bonus_gain =
                            relative_bonus_swing(game, me, *winner_idx, winner_price, traded, 0.4)
                                * 0.45;
                        cash_val + stock_val + bonus_gain
                    },
                );
                TurnAction::ResolveMerger(sell, trade)
            }
            TurnPhase::BuyStock(buyable) => {
                let cash = game.players[me].cash;
                let reserve = 1600.0 * (1.0 - progress).powf(1.2);
                let order = best_buy_order(game, buyable, cash, |order, cost| {
                    let mut value = 0.0;
                    for (c, &qty) in order.iter().enumerate() {
                        if qty == 0 {
                            continue;
                        }
                        let pos = ChainPosition::analyze(game, me, c);
                        let bonus_gain = relative_bonus_swing(game, me, c, pos.price, qty, 0.4);
                        // Banker loves high-ROI minority snipes and cheap majority steals!
                        let roi_weight = if pos.is_safe() { 0.8 } else { 0.65 };
                        let share_cost = (qty * pos.price) as f64;
                        let roi_boost = if share_cost > 0.0 && bonus_gain > 0.0 {
                            (bonus_gain / share_cost).min(10.0) * 80.0
                        } else {
                            0.0
                        };
                        // Don't waste cash on uncatchable chains.
                        let waste_penalty = if pos.opp_locked_majority(pos.my_shares + qty)
                            && pos.opp_locked_second(pos.my_shares + qty)
                        {
                            -share_cost * 0.5
                        } else {
                            0.0
                        };
                        value += bonus_gain * roi_weight + roi_boost + waste_penalty;
                    }
                    // Strong liquidity preference early/mid game.
                    let rem_cash = (cash - cost) as f64;
                    let liquidity_penalty = if rem_cash < reserve {
                        (reserve - rem_cash) * (0.9 - 0.5 * progress)
                    } else {
                        0.0
                    };
                    value - cost as f64 * (0.35 - 0.25 * progress) - liquidity_penalty
                });
                TurnAction::BuyStock(order)
            }
            TurnPhase::GameOver(_) => TurnAction::PlaceTile(0),
        }
    }
}

// ---------------------------------------------------------------------------
// 5. TycoonAgent — Tier 3 luxury empire builder & majority locker
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TycoonAgent;
impl Agent for TycoonAgent {
    fn choose_action(&self, game: &GameState) -> TurnAction {
        let me = game.current_player();
        let progress = game_progress(game);
        match &game.turn_state.phase {
            TurnPhase::PlaceTile(tile_inds) => {
                let my_tiles = &game.players[me].tiles;
                let sizes = game.board.chain_sizes();
                let best = pick_best(tile_inds, |idx| {
                    let tile = my_tiles[idx];
                    match game.board.tile_effect(tile) {
                        TileEffect::LoneHotel => 20.0,
                        TileEffect::CreateChain { initial_size } => {
                            let best_tier = (0..MAX_NUM_CHAINS)
                                .filter(|&c| sizes[c] == 0)
                                .map(chain_tier)
                                .max()
                                .unwrap_or(0);
                            350.0 + best_tier as f64 * 250.0 + initial_size as f64 * 40.0
                        }
                        TileEffect::GrowChain {
                            chain, new_size, ..
                        } => {
                            let mut next = *sizes;
                            next[chain] = new_size;
                            let eg = endgame_score_adjustment(game, me, &next);
                            let pos = ChainPosition::analyze(game, me, chain);
                            let tier = chain_tier(chain) as f64;
                            let leads = pos.my_shares >= pos.opp_best && pos.my_shares > 0;
                            let safe_push = if !pos.is_safe() && new_size >= SAFE_CHAIN_SIZE {
                                if leads { 900.0 } else { -700.0 }
                            } else {
                                0.0
                            };
                            let growth_val = if leads {
                                250.0 + tier * 150.0 + pos.my_shares as f64 * 40.0
                            } else {
                                -120.0 - pos.opp_best as f64 * 25.0
                            };
                            eg + safe_push + growth_val
                        }
                        TileEffect::MergeChains {
                            winners,
                            chains,
                            added_hotels,
                        } => {
                            let mut best_m = f64::NEG_INFINITY;
                            for &w in &winners {
                                let mut next = *sizes;
                                let mut w_size = sizes[w] + added_hotels;
                                for &c in &chains {
                                    if c != w {
                                        w_size += sizes[c];
                                        next[c] = 0;
                                    }
                                }
                                next[w] = w_size;
                                let eg = endgame_score_adjustment(game, me, &next);
                                let val =
                                    eval_merger_winner(game, me, w, &chains, added_hotels, 0.25);
                                let tier_boost = chain_tier(w) as f64 * 220.0;
                                best_m = best_m.max(val + tier_boost + eg);
                            }
                            best_m
                        }
                    }
                });
                TurnAction::PlaceTile(best)
            }
            TurnPhase::CreateChain(_, chain_inds) => {
                // Strongly prefers luxury Tier 3 chains (Phoenix/Diamond/Globe), then dormant shares.
                let best = pick_best(chain_inds, |c| {
                    chain_tier(c) as f64 * 500.0 + game.players[me].stocks[c] as f64 * 250.0
                });
                TurnAction::CreateChain(best)
            }
            TurnPhase::PickWinningChain(choices, merging_chains) => {
                if choices.len() == 1 {
                    return TurnAction::PickWinningChain(choices[0]);
                }
                // Keep the luxury/dominant chain as survivor!
                let best = pick_best(choices, |w| {
                    chain_tier(w) as f64 * 600.0
                        + game.players[me].stocks[w] as f64 * 200.0
                        + eval_merger_winner(game, me, w, merging_chains, 1, 0.4) * 0.5
                });
                TurnAction::PickWinningChain(best)
            }
            TurnPhase::DistributeBonuses(_, _, _) => TurnAction::AcceptBonus,
            TurnPhase::ResolveMerger(winner_idx, loser_inds, player_idx) => {
                // Aggressively consolidates into surviving big/luxury chains via 2:1 trading.
                let me = *player_idx;
                let loser_idx = loser_inds[0];
                let loser_shares = game.players[me].stocks[loser_idx];
                if loser_shares == 0 {
                    return TurnAction::ResolveMerger(0, 0);
                }
                let loser_price = game.stock_price(loser_idx) as f64;
                let winner_price = game.stock_price(*winner_idx);
                let winner_tier = chain_tier(*winner_idx) as f64;
                let (sell, trade) = best_merger_disposal(
                    loser_shares,
                    game.market_shares(*winner_idx),
                    |sell, trade, keep| {
                        if keep > 0 {
                            return -1e9;
                        }
                        let traded = trade / 2;
                        let cash_val = sell as f64 * loser_price * 0.9;
                        let stock_val = traded as f64 * (winner_price as f64 + 200.0 * winner_tier);
                        let bonus_gain =
                            relative_bonus_swing(game, me, *winner_idx, winner_price, traded, 0.3)
                                * 0.6;
                        cash_val + stock_val + bonus_gain
                    },
                );
                TurnAction::ResolveMerger(sell, trade)
            }
            TurnPhase::BuyStock(buyable) => {
                let cash = game.players[me].cash;
                let has_higher_tier =
                    (2..MAX_NUM_CHAINS).any(|c| buyable[c] > 0 && game.stock_price(c) <= cash);
                let order = best_buy_order(game, buyable, cash, |order, cost| {
                    let mut score = 0.0;
                    let mut distinct_chains = 0;
                    for (c, &qty) in order.iter().enumerate() {
                        if qty == 0 {
                            continue;
                        }
                        distinct_chains += 1;
                        let pos = ChainPosition::analyze(game, me, c);
                        let new_shares = pos.my_shares + qty;
                        let tier = chain_tier(c) as f64;
                        let bonus_gain = relative_bonus_swing(game, me, c, pos.price, qty, 0.25);
                        // Stubbornly favors luxury Tier 2/3 empires; shuns cheap Tier 1 chains!
                        let tier_pref = if chain_tier(c) == 0 && has_higher_tier {
                            -(qty as f64) * 350.0
                        } else {
                            qty as f64 * (100.0 + tier * 260.0)
                        };
                        let safe_pref = if pos.is_safe() {
                            qty as f64 * 160.0
                        } else {
                            0.0
                        };
                        let lock_bonus = if !pos.is_locked_majority(pos.my_shares)
                            && pos.is_locked_majority(new_shares)
                        {
                            950.0 + tier * 300.0
                        } else if new_shares > pos.opp_best && pos.my_shares <= pos.opp_best {
                            450.0
                        } else if !pos.opp_locked_majority(new_shares) && new_shares <= pos.opp_best
                        {
                            qty as f64 * 100.0
                        } else if pos.is_locked_majority(pos.my_shares) {
                            -(qty as f64) * 180.0
                        } else {
                            0.0
                        };
                        score += bonus_gain * 0.65 + tier_pref + safe_pref + lock_bonus;
                    }
                    // Strongly prefers concentrating into 1 empire over diversifying.
                    if distinct_chains == 1 && cost > 0 {
                        score += 200.0;
                    }
                    let rem_cash = (cash - cost) as f64;
                    let reserve = 350.0 * (1.0 - progress);
                    if rem_cash < reserve {
                        score -= (reserve - rem_cash) * 0.35;
                    }
                    score - cost as f64 * 0.10
                });
                TurnAction::BuyStock(order)
            }
            TurnPhase::GameOver(_) => TurnAction::PlaceTile(0),
        }
    }
}

// ---------------------------------------------------------------------------
// 6. SharkAgent — Cutthroat opponent-aware tactician + hand-board synergy
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SharkAgent;
impl Agent for SharkAgent {
    fn choose_action(&self, game: &GameState) -> TurnAction {
        let me = game.current_player();
        let progress = game_progress(game);
        match &game.turn_state.phase {
            TurnPhase::PlaceTile(tile_inds) => {
                let my_tiles = &game.players[me].tiles;
                let sizes = game.board.chain_sizes();
                let best = pick_best(tile_inds, |idx| {
                    let tile = my_tiles[idx];
                    match game.board.tile_effect(tile) {
                        TileEffect::LoneHotel => 30.0,
                        TileEffect::CreateChain { initial_size } => {
                            // Score the best chain we can create while checking opponent dormant piles!
                            let mut best_c = f64::NEG_INFINITY;
                            for c in 0..MAX_NUM_CHAINS {
                                if sizes[c] != 0 {
                                    continue;
                                }
                                let p = chain_stock_price(c, initial_size) as f64;
                                let my_d = game.players[me].stocks[c] as f64;
                                let opp_d =
                                    game.players
                                        .iter()
                                        .enumerate()
                                        .filter(|&(i, _)| i != me)
                                        .map(|(_, pl)| pl.stocks[c])
                                        .max()
                                        .unwrap_or(0) as f64;
                                let free = if game.market_shares(c) > 0 { p } else { 0.0 };
                                best_c = best_c.max(free * 1.4 + (my_d - opp_d) * p * 1.5);
                            }
                            best_c
                        }
                        TileEffect::GrowChain {
                            chain, new_size, ..
                        } => {
                            let mut next = *sizes;
                            next[chain] = new_size;
                            let eg = endgame_score_adjustment(game, me, &next);
                            let old_p = chain_stock_price(chain, sizes[chain]) as f64;
                            let new_p = chain_stock_price(chain, new_size) as f64;
                            let pos = ChainPosition::analyze(game, me, chain);
                            let stock_swing =
                                (pos.my_shares as f64 - pos.opp_best as f64) * (new_p - old_p);
                            let safe_swing = if !pos.is_safe() && new_size >= SAFE_CHAIN_SIZE {
                                let b = bonuses_with_delta(game, chain, new_p as usize, me, 0);
                                margin_vs_best_opponent(&b, me) * 0.45
                            } else {
                                0.0
                            };
                            eg + stock_swing + safe_swing
                        }
                        TileEffect::MergeChains {
                            winners,
                            chains,
                            added_hotels,
                        } => {
                            let mut best_m = f64::NEG_INFINITY;
                            for &w in &winners {
                                let mut next = *sizes;
                                let mut w_size = sizes[w] + added_hotels;
                                for &c in &chains {
                                    if c != w {
                                        w_size += sizes[c];
                                        next[c] = 0;
                                    }
                                }
                                next[w] = w_size;
                                let eg = endgame_score_adjustment(game, me, &next);
                                // Cutthroat: strongly penalizes feeding opponents!
                                let val =
                                    eval_merger_winner(game, me, w, &chains, added_hotels, 1.0);
                                best_m = best_m.max(val + eg);
                            }
                            best_m
                        }
                    }
                });
                TurnAction::PlaceTile(best)
            }
            TurnPhase::CreateChain(tile, chain_inds) => {
                let init_size = 1 + game.board.num_neighbors(*tile);
                let best = pick_best(chain_inds, |c| {
                    let p = chain_stock_price(c, init_size) as f64;
                    let my_d = game.players[me].stocks[c] as f64;
                    let opp_d = game
                        .players
                        .iter()
                        .enumerate()
                        .filter(|&(i, _)| i != me)
                        .map(|(_, pl)| pl.stocks[c])
                        .max()
                        .unwrap_or(0) as f64;
                    let free = if game.market_shares(c) > 0 { p } else { 0.0 };
                    // Never resurrect a chain where an opponent holds a bigger dormant stack!
                    free + (my_d - opp_d * 1.4) * p * 1.8
                });
                TurnAction::CreateChain(best)
            }
            TurnPhase::PickWinningChain(choices, merging_chains) => {
                if choices.len() == 1 {
                    return TurnAction::PickWinningChain(choices[0]);
                }
                let best = pick_best(choices, |w| {
                    eval_merger_winner(game, me, w, merging_chains, 1, 1.0)
                });
                TurnAction::PickWinningChain(best)
            }
            TurnPhase::DistributeBonuses(_, _, _) => TurnAction::AcceptBonus,
            TurnPhase::ResolveMerger(winner_idx, loser_inds, player_idx) => {
                let me = *player_idx;
                let loser_idx = loser_inds[0];
                let loser_shares = game.players[me].stocks[loser_idx];
                if loser_shares == 0 {
                    return TurnAction::ResolveMerger(0, 0);
                }
                let loser_price = game.stock_price(loser_idx) as f64;
                let winner_price = game.stock_price(*winner_idx);
                let syn = analyze_hand_synergy(game, me);
                let keep_val = if progress < 0.55 && syn.can_found {
                    loser_price * 1.1
                } else {
                    0.0
                };
                let cash_mult = 1.18 - 0.18 * progress;
                let (sell, trade) = best_merger_disposal(
                    loser_shares,
                    game.market_shares(*winner_idx),
                    |sell, trade, keep| {
                        let traded = trade / 2;
                        let cash_val = sell as f64 * loser_price * cash_mult;
                        let stock_val = traded as f64 * winner_price as f64;
                        let bonus_swing =
                            relative_bonus_swing(game, me, *winner_idx, winner_price, traded, 0.85)
                                * 0.65;
                        cash_val + stock_val + bonus_swing + keep as f64 * keep_val
                    },
                );
                TurnAction::ResolveMerger(sell, trade)
            }
            TurnPhase::BuyStock(buyable) => {
                let cash = game.players[me].cash;
                let syn = analyze_hand_synergy(game, me);
                let reserve = 1000.0 * (1.0 - progress);
                let order = best_buy_order(game, buyable, cash, |order, cost| {
                    let mut value = 0.0;
                    for (c, &qty) in order.iter().enumerate() {
                        if qty == 0 {
                            continue;
                        }
                        let pos = ChainPosition::analyze(game, me, c);
                        let new_shares = pos.my_shares + qty;
                        // Relative bonus swing (my gain + opponent denial!).
                        let swing = relative_bonus_swing(game, me, c, pos.price, qty, 0.85);
                        let realization = if pos.is_safe() {
                            0.85
                        } else {
                            0.65 + syn.merge_loser[c].min(1.0) * 0.3
                        };
                        // Hand-board insider trading synergy!
                        let hand_boost =
                            qty as f64 * (syn.merge_loser[c] * 260.0 + syn.grow[c] * 110.0);
                        // Penalize dead buys (already locked majority or uncatchable 2nd).
                        let dead_penalty = if pos.is_locked_majority(pos.my_shares)
                            || (pos.opp_locked_majority(new_shares)
                                && pos.opp_locked_second(new_shares))
                        {
                            -((qty * pos.price) as f64) * 0.55
                        } else {
                            0.0
                        };
                        // Modest credit for moving closer to contested 1st/2nd.
                        let contest =
                            if !pos.opp_locked_majority(new_shares) && new_shares <= pos.opp_best {
                                qty as f64 * 90.0
                            } else {
                                0.0
                            };
                        value += swing * realization + hand_boost + contest + dead_penalty;
                    }
                    let rem_cash = (cash - cost) as f64;
                    let liq = if rem_cash < reserve {
                        (reserve - rem_cash) * (0.65 - 0.45 * progress)
                    } else {
                        0.0
                    };
                    value - cost as f64 * (0.22 - 0.16 * progress) - liq
                });
                TurnAction::BuyStock(order)
            }
            TurnPhase::GameOver(_) => TurnAction::PlaceTile(0),
        }
    }
}

// ---------------------------------------------------------------------------
// 7. StrategistAgent — Spatial board vision, coupled tile+buy lookahead,
//    buy-first-merge-next retention, and overall-leader targeting
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StrategistAgent;
impl StrategistAgent {
    /// Expected marginal value of adding `extra` shares of `chain` for `me`
    /// under hypothetical `chain_size`, `market_avail`, and `base_my_shares`.
    #[allow(clippy::too_many_arguments)]
    fn position_equity_at(
        game: &GameState,
        me: usize,
        chain: usize,
        chain_size: usize,
        market_avail: usize,
        base_my_shares: usize,
        extra: usize,
        syn: &HandSynergy,
        spatial: &SpatialMetrics,
        opp_weights: &[f64],
        progress: f64,
    ) -> f64 {
        if chain_size == 0 || extra == 0 {
            return 0.0;
        }
        let price = chain_stock_price(chain, chain_size);
        let pos = ChainPosition::analyze(game, me, chain);
        let new_shares = base_my_shares + extra;
        let is_safe = chain_size >= SAFE_CHAIN_SIZE;
        let share_cost = (extra * price) as f64;

        // 1. Leader-weighted bonus swing (self gain + denying overall contenders).
        let bonus_swing =
            weighted_bonus_swing(game, me, chain, price, base_my_shares, extra, opp_weights);

        // Realization probability informed by BOTH own hand AND spatial merge-trigger squares!
        let spatial_merge_prob = (spatial.merge_loser_triggers[chain] as f64 * 0.09).min(0.27);
        let hand_merge_boost = (syn.merge_loser[chain] * 0.28).min(0.32);
        let realization = if is_safe {
            0.92 + 0.08 * progress
        } else {
            (0.72 + spatial_merge_prob + hand_merge_boost).min(1.12)
        };

        // 2. Capital efficiency (ROI): early/mid game, cheap high-ROI bonus flips compound!
        let roi_bonus = if bonus_swing > 0.0 && share_cost > 0.0 {
            let roi = (bonus_swing / share_cost).min(14.0);
            roi * 145.0 * (1.0 - 0.50 * progress)
        } else {
            0.0
        };

        // 3. Trajectory & lock credit toward contested 1st/2nd place.
        //    Don't waste early cash padding a lead past opp_best + 1 unless it permanently locks
        //    majority; keep cash liquid to win contested chains or counter-buy later.
        let mut strategic = 0.0;
        let unit_bonus = (price * 5) as f64;
        let already_locked = base_my_shares > pos.opp_best + market_avail;
        let newly_locked = new_shares > pos.opp_best + market_avail.saturating_sub(extra);
        let opp_locked_1st = pos.opp_best > new_shares + market_avail.saturating_sub(extra);
        let opp_locked_2nd = pos.opp_second > new_shares + market_avail.saturating_sub(extra);

        if !already_locked {
            if newly_locked {
                strategic += unit_bonus * 0.30;
            } else if new_shares > pos.opp_best + 1 {
                let excess = new_shares - (pos.opp_best + 1).max(base_my_shares);
                strategic -= excess as f64 * (price as f64) * (0.40 * (1.0 - 0.5 * progress));
            } else if !opp_locked_1st && new_shares <= pos.opp_best {
                let gap = pos.opp_best - new_shares;
                if gap <= 3 {
                    strategic += extra as f64 * unit_bonus * (0.14 / (gap as f64 + 1.0));
                }
            } else if !opp_locked_2nd && new_shares <= pos.opp_second {
                let gap = pos.opp_second - new_shares;
                if gap <= 2 {
                    strategic += extra as f64 * unit_bonus * (0.10 / (gap as f64 + 1.0));
                }
            }
        }

        // 4. Spatial merge-arbitrage & growth appreciation (when not already padding a lead).
        let spatial_arb = if !is_safe && base_my_shares <= pos.opp_best + 1 {
            extra as f64 * spatial.merge_arb_triggers[chain].min(2.5) * 70.0
        } else {
            0.0
        };
        let growth_room = (spatial.grow_triggers[chain] as f64 / 6.0).clamp(0.25, 1.2);
        let appreciation = if chain_size <= 5 && base_my_shares <= pos.opp_best {
            extra as f64 * (95.0 * growth_room * (1.0 - 0.55 * progress))
        } else {
            0.0
        };

        // 5. Hand-board insider-trading synergy.
        let hand_val = extra as f64
            * (syn.merge_loser[chain] * (price as f64 * 0.80) + syn.grow[chain] * 100.0);

        // 6. Dead-buy penalty if already locked majority or locked out of both 1st and 2nd.
        let dead_penalty = if already_locked || (opp_locked_1st && opp_locked_2nd) {
            -share_cost * (0.75 - 0.25 * progress)
        } else {
            0.0
        };

        bonus_swing * realization
            + roi_bonus
            + strategic
            + spatial_arb
            + appreciation
            + hand_val
            + dead_penalty
    }

    /// Evaluate the optimal `BuyStock` order and its score under a hypothetical post-tile state.
    #[allow(clippy::too_many_arguments)]
    fn solve_buy_stock(
        game: &GameState,
        me: usize,
        sizes: &[usize; MAX_NUM_CHAINS],
        market: &[usize; MAX_NUM_CHAINS],
        my_stocks: &[usize; MAX_NUM_CHAINS],
        cash: usize,
        syn: &HandSynergy,
        spatial: &SpatialMetrics,
        opp_weights: &[f64],
        progress: f64,
    ) -> ([usize; MAX_NUM_CHAINS], f64) {
        let mut active_chains = [0usize; MAX_NUM_CHAINS];
        let mut prices = [0usize; MAX_NUM_CHAINS];
        let mut num_active = 0;
        for c in 0..MAX_NUM_CHAINS {
            if sizes[c] > 1 && market[c] > 0 {
                let price = chain_stock_price(c, sizes[c]);
                if price <= cash {
                    active_chains[num_active] = c;
                    prices[num_active] = price;
                    num_active += 1;
                }
            }
        }

        let target_reserve = 1050.0 * (1.0 - progress).powf(1.2);
        let cash_cost_rate = 0.28 * (1.0 - 0.85 * progress);

        let score_order = |order: &[usize; MAX_NUM_CHAINS], cost: usize| -> f64 {
            let mut value = 0.0;
            for (c, &qty) in order.iter().enumerate() {
                if qty == 0 {
                    continue;
                }
                value += Self::position_equity_at(
                    game,
                    me,
                    c,
                    sizes[c],
                    market[c],
                    my_stocks[c],
                    qty,
                    syn,
                    spatial,
                    opp_weights,
                    progress,
                );
            }
            let rem_cash = (cash - cost) as f64;
            let liquidity_penalty = if rem_cash < target_reserve {
                (target_reserve - rem_cash) * (0.60 * (1.0 - progress))
            } else {
                0.0
            };
            value - cost as f64 * cash_cost_rate - liquidity_penalty
        };

        let mut best_order = [0; MAX_NUM_CHAINS];
        let mut best_score = score_order(&best_order, 0);
        let mut order = [0; MAX_NUM_CHAINS];

        #[allow(clippy::too_many_arguments)]
        fn dfs<F: Fn(&[usize; MAX_NUM_CHAINS], usize) -> f64>(
            start: usize,
            left: usize,
            cost: usize,
            cash: usize,
            active: &[usize],
            prices: &[usize],
            market: &[usize; MAX_NUM_CHAINS],
            order: &mut [usize; MAX_NUM_CHAINS],
            best_order: &mut [usize; MAX_NUM_CHAINS],
            best_score: &mut f64,
            score_order: &F,
        ) {
            if left == 0 {
                return;
            }
            for i in start..active.len() {
                let c = active[i];
                let price = prices[i];
                if order[c] < market[c] && cost + price <= cash {
                    order[c] += 1;
                    let new_cost = cost + price;
                    let score = score_order(order, new_cost);
                    if score > *best_score {
                        *best_score = score;
                        *best_order = *order;
                    }
                    dfs(
                        i,
                        left - 1,
                        new_cost,
                        cash,
                        active,
                        prices,
                        market,
                        order,
                        best_order,
                        best_score,
                        score_order,
                    );
                    order[c] -= 1;
                }
            }
        }

        dfs(
            0,
            BUY_LIMIT,
            0,
            cash,
            &active_chains[..num_active],
            &prices[..num_active],
            market,
            &mut order,
            &mut best_order,
            &mut best_score,
            &score_order,
        );
        (best_order, best_score)
    }

    /// Estimate the upside of holding a merger tile for 1 turn so we can buy shares
    /// of its losing chain(s) first, discounted by the risk an opponent merges it first.
    fn premature_merge_cost(
        game: &GameState,
        me: usize,
        winner: usize,
        chains: &[usize],
        spatial: &SpatialMetrics,
        opp_weights: &[f64],
    ) -> f64 {
        let my_cash = game.players[me].cash;
        let sizes = game.board.chain_sizes();
        let mut best_hold_upside = 0.0_f64;

        for &c in chains {
            if c == winner {
                continue;
            }
            let price = chain_stock_price(c, sizes[c]);
            let avail = game.market_shares(c);
            if price == 0 || avail == 0 || price > my_cash {
                continue;
            }
            let max_buy = (my_cash / price).min(BUY_LIMIT).min(avail);
            let base_shares = game.players[me].stocks[c];
            let extra_swing =
                weighted_bonus_swing(game, me, c, price, base_shares, max_buy, opp_weights);
            if extra_swing < 1000.0 {
                continue;
            }
            // If `spatial.merge_loser_triggers[c] <= 1`, our tile is the ONLY square that
            // can trigger this merger — holding it for 1 turn is virtually risk-free!
            let other_triggers = spatial.merge_loser_triggers[c].saturating_sub(1) as f64;
            let survival_prob = 1.0 / (1.0 + 0.55 * other_triggers);
            let net_upside = (extra_swing - (max_buy * price) as f64 * 0.25) * survival_prob;
            best_hold_upside = best_hold_upside.max(net_upside);
        }
        best_hold_upside
    }
}

impl Agent for StrategistAgent {
    fn choose_action(&self, game: &GameState) -> TurnAction {
        let me = game.current_player();
        let progress = game_progress(game);
        let opp_weights = opponent_threat_weights(game, me);

        match &game.turn_state.phase {
            TurnPhase::PlaceTile(tile_inds) => {
                let my_tiles = &game.players[me].tiles;
                let sizes = game.board.chain_sizes();
                let my_cash = game.players[me].cash;
                let my_stocks = game.players[me].stocks;
                let mut base_market = [0; MAX_NUM_CHAINS];
                for (c, slot) in base_market.iter_mut().enumerate() {
                    *slot = game.market_shares(c);
                }
                let spatial = game.board.spatial_metrics();
                let syn = analyze_hand_synergy(game, me);
                let base_vals = projected_values(game, sizes);
                let base_margin = margin_vs_best_opponent(&base_vals, me);
                let cash_mult = 1.24 - 0.24 * progress;

                // Baseline follow-up BuyStock score (if board & cash stay unchanged).
                let (_, base_buy_score) = Self::solve_buy_stock(
                    game,
                    me,
                    sizes,
                    &base_market,
                    &my_stocks,
                    my_cash,
                    &syn,
                    &spatial,
                    &opp_weights,
                    progress,
                );

                // Check whether we have a non-merging waiting tile so holding a merger tile is viable.
                let has_waiting_tile = tile_inds.iter().any(|&i| {
                    !matches!(
                        game.board.tile_effect(my_tiles[i]),
                        TileEffect::MergeChains { .. }
                    )
                });

                let best = pick_best(tile_inds, |idx| {
                    let tile = my_tiles[idx];
                    match game.board.tile_effect(tile) {
                        TileEffect::LoneHotel => {
                            // Spatial setup awareness: prefer spots near our own chains, avoid feeding rivals.
                            let near_mask = game.board.chains_within_two(tile);
                            let mut setup = 25.0;
                            for c in 0..MAX_NUM_CHAINS {
                                if (near_mask & (1 << c)) != 0 {
                                    let pos = ChainPosition::analyze(game, me, c);
                                    if pos.my_shares > pos.opp_best {
                                        setup += 35.0;
                                    } else if pos.opp_best > pos.my_shares {
                                        setup -= 25.0;
                                    }
                                }
                            }
                            setup
                        }
                        TileEffect::CreateChain { initial_size } => {
                            let mut best_found = f64::NEG_INFINITY;
                            for c in 0..MAX_NUM_CHAINS {
                                if sizes[c] != 0 {
                                    continue;
                                }
                                let price = chain_stock_price(c, initial_size);
                                let mut next_sizes = *sizes;
                                next_sizes[c] = initial_size;
                                let mut next_market = base_market;
                                let mut next_stocks = my_stocks;
                                let free_val = if next_market[c] > 0 {
                                    next_market[c] -= 1;
                                    next_stocks[c] += 1;
                                    price as f64 * 1.45
                                } else {
                                    0.0
                                };
                                let my_d = my_stocks[c] as f64;
                                let opp_d = game
                                    .players
                                    .iter()
                                    .enumerate()
                                    .filter(|&(i, _)| i != me)
                                    .map(|(i, pl)| opp_weights[i] * pl.stocks[c] as f64)
                                    .fold(0.0_f64, f64::max);
                                let dormant = (my_d - opp_d * 1.3) * (price as f64 * 2.2);

                                // Coupled BuyStock lookahead on the post-founding board!
                                let (_, buy_score) = Self::solve_buy_stock(
                                    game,
                                    me,
                                    &next_sizes,
                                    &next_market,
                                    &next_stocks,
                                    my_cash,
                                    &syn,
                                    &spatial,
                                    &opp_weights,
                                    progress,
                                );
                                let buy_delta = (buy_score - base_buy_score) * 0.45;
                                best_found = best_found.max(free_val + dormant + buy_delta);
                            }
                            best_found
                        }
                        TileEffect::GrowChain {
                            chain, new_size, ..
                        } => {
                            let mut next_sizes = *sizes;
                            next_sizes[chain] = new_size;
                            let eg = endgame_score_adjustment(game, me, &next_sizes);
                            let old_p = chain_stock_price(chain, sizes[chain]) as f64;
                            let new_p = chain_stock_price(chain, new_size) as f64;
                            let pos = ChainPosition::analyze(game, me, chain);
                            let max_opp_weighted = game
                                .players
                                .iter()
                                .enumerate()
                                .filter(|&(i, _)| i != me)
                                .map(|(i, pl)| opp_weights[i] * pl.stocks[chain] as f64)
                                .fold(0.0_f64, f64::max);
                            let stock_swing =
                                (pos.my_shares as f64 - max_opp_weighted) * (new_p - old_p);
                            let safe_swing = if !pos.is_safe() && new_size >= SAFE_CHAIN_SIZE {
                                let b = bonuses_with_delta(game, chain, new_p as usize, me, 0);
                                let max_opp_b = b
                                    .iter()
                                    .enumerate()
                                    .filter(|&(i, _)| i != me)
                                    .map(|(i, &v)| opp_weights[i] * v as f64)
                                    .fold(0.0_f64, f64::max);
                                (b[me] as f64 - max_opp_b) * 0.55
                            } else {
                                0.0
                            };
                            // Coupled BuyStock lookahead (notices if growing raises the price of
                            // a chain we were about to buy cheaply!).
                            let buy_delta = if new_p != old_p {
                                let (_, buy_score) = Self::solve_buy_stock(
                                    game,
                                    me,
                                    &next_sizes,
                                    &base_market,
                                    &my_stocks,
                                    my_cash,
                                    &syn,
                                    &spatial,
                                    &opp_weights,
                                    progress,
                                );
                                (buy_score - base_buy_score) * 0.45
                            } else {
                                0.0
                            };
                            eg + stock_swing + safe_swing + buy_delta
                        }
                        TileEffect::MergeChains {
                            winners,
                            chains,
                            added_hotels,
                        } => {
                            let mut best_m = f64::NEG_INFINITY;
                            for &w in &winners {
                                let mut next_sizes = *sizes;
                                let mut w_size = sizes[w] + added_hotels;
                                let mut sell_cash_est = 0usize;
                                for &c in &chains {
                                    if c != w {
                                        w_size += sizes[c];
                                        next_sizes[c] = 0;
                                        sell_cash_est +=
                                            my_stocks[c] * chain_stock_price(c, sizes[c]);
                                    }
                                }
                                next_sizes[w] = w_size;
                                let eg = endgame_score_adjustment(game, me, &next_sizes);
                                let (val, cash_bonus) = eval_merger_winner_weighted(
                                    game,
                                    me,
                                    w,
                                    &chains,
                                    added_hotels,
                                    &opp_weights,
                                );

                                // Coupled BuyStock lookahead using post-merger cash & surviving chains!
                                let post_cash = my_cash + cash_bonus + sell_cash_est;
                                let (_, buy_score) = Self::solve_buy_stock(
                                    game,
                                    me,
                                    &next_sizes,
                                    &base_market,
                                    &my_stocks,
                                    post_cash,
                                    &syn,
                                    &spatial,
                                    &opp_weights,
                                    progress,
                                );
                                let buy_delta = (buy_score - base_buy_score) * 0.45;

                                // "Buy first, merge next turn": if holding this merger tile 1 turn
                                // lets us buy into the defunct chain first (especially if our tile is
                                // the sole trigger!), discount merging prematurely.
                                let hold_penalty = if eg == 0.0 && has_waiting_tile {
                                    Self::premature_merge_cost(
                                        game,
                                        me,
                                        w,
                                        &chains,
                                        &spatial,
                                        &opp_weights,
                                    ) * 0.55
                                } else {
                                    0.0
                                };

                                let catchup = if base_margin < -1500.0 { 120.0 } else { 0.0 };
                                best_m = best_m
                                    .max(val * cash_mult + eg + buy_delta + catchup - hold_penalty);
                            }
                            best_m
                        }
                    }
                });
                TurnAction::PlaceTile(best)
            }
            TurnPhase::CreateChain(tile, chain_inds) => {
                let init_size = 1 + game.board.num_neighbors(*tile);
                let my_cash = game.players[me].cash;
                let sizes = game.board.chain_sizes();
                let my_stocks = game.players[me].stocks;
                let mut base_market = [0; MAX_NUM_CHAINS];
                for (c, slot) in base_market.iter_mut().enumerate() {
                    *slot = game.market_shares(c);
                }
                let spatial = game.board.spatial_metrics();
                let syn = analyze_hand_synergy(game, me);

                let best = pick_best(chain_inds, |c| {
                    let price = chain_stock_price(c, init_size);
                    let mut next_sizes = *sizes;
                    next_sizes[c] = init_size;
                    let mut next_market = base_market;
                    let mut next_stocks = my_stocks;
                    let free_val = if next_market[c] > 0 {
                        next_market[c] -= 1;
                        next_stocks[c] += 1;
                        price as f64 * 1.4
                    } else {
                        0.0
                    };
                    let my_d = my_stocks[c] as f64;
                    let opp_d = game
                        .players
                        .iter()
                        .enumerate()
                        .filter(|&(i, _)| i != me)
                        .map(|(i, pl)| opp_weights[i] * pl.stocks[c] as f64)
                        .fold(0.0_f64, f64::max);
                    let dormant = (my_d - opp_d * 1.4) * (price as f64 * 2.5);
                    let (_, buy_score) = Self::solve_buy_stock(
                        game,
                        me,
                        &next_sizes,
                        &next_market,
                        &next_stocks,
                        my_cash,
                        &syn,
                        &spatial,
                        &opp_weights,
                        progress,
                    );
                    free_val + dormant + buy_score * 0.45
                });
                TurnAction::CreateChain(best)
            }
            TurnPhase::PickWinningChain(choices, merging_chains) => {
                if choices.len() == 1 {
                    return TurnAction::PickWinningChain(choices[0]);
                }
                let best = pick_best(choices, |w| {
                    eval_merger_winner_weighted(game, me, w, merging_chains, 1, &opp_weights).0
                });
                TurnAction::PickWinningChain(best)
            }
            TurnPhase::DistributeBonuses(_, _, _) => TurnAction::AcceptBonus,
            TurnPhase::ResolveMerger(winner_idx, loser_inds, player_idx) => {
                let me = *player_idx;
                let loser_idx = loser_inds[0];
                let loser_shares = game.players[me].stocks[loser_idx];
                if loser_shares == 0 {
                    return TurnAction::ResolveMerger(0, 0);
                }
                let loser_price = game.stock_price(loser_idx) as f64;
                let winner_price = game.stock_price(*winner_idx);
                let syn = analyze_hand_synergy(game, me);
                let winner_pos = ChainPosition::analyze(game, me, *winner_idx);

                // Active player gets an immediate BuyStock phase right after this merger!
                let is_active = me == game.turn_state.player;
                let active_liquidity_boost = if is_active && game.players[me].cash < 1800 {
                    0.14 * (1.0 - progress)
                } else {
                    0.0
                };
                let cash_mult = 1.24 - 0.24 * progress + active_liquidity_boost;

                let keep_val = if progress < 0.50 && syn.can_found {
                    loser_price * (1.15 - 0.5 * progress)
                } else {
                    0.0
                };
                let (sell, trade) = best_merger_disposal(
                    loser_shares,
                    game.market_shares(*winner_idx),
                    |sell, trade, keep| {
                        let traded = trade / 2;
                        let cash_val = sell as f64 * loser_price * cash_mult;
                        let stock_val = traded as f64 * winner_price as f64;
                        let bonus_val = if traded > 0 {
                            weighted_bonus_swing(
                                game,
                                me,
                                *winner_idx,
                                winner_price,
                                winner_pos.my_shares,
                                traded,
                                &opp_weights,
                            ) * if winner_pos.is_safe() { 0.90 } else { 0.72 }
                        } else {
                            0.0
                        };
                        let kept_eff = keep.min(4) as f64 + keep.saturating_sub(4) as f64 * 0.3;
                        cash_val + stock_val + bonus_val + kept_eff * keep_val
                    },
                );
                TurnAction::ResolveMerger(sell, trade)
            }
            TurnPhase::BuyStock(buyable) => {
                let cash = game.players[me].cash;
                let syn = analyze_hand_synergy(game, me);
                let spatial = game.board.spatial_metrics();
                let (order, _) = Self::solve_buy_stock(
                    game,
                    me,
                    game.board.chain_sizes(),
                    buyable,
                    &game.players[me].stocks,
                    cash,
                    &syn,
                    &spatial,
                    &opp_weights,
                    progress,
                );
                TurnAction::BuyStock(order)
            }
            TurnPhase::GameOver(_) => TurnAction::PlaceTile(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game::TurnAction;

    fn make_game_with_players(num_players: usize) -> GameState {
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
        GameState::new(num_players, &mut rng, chain_names)
    }

    fn make_game() -> GameState {
        make_game_with_players(2)
    }

    #[test]
    fn test_random_agent() {
        let mut game = make_game();
        let ai = create_agent_by_index(0);
        let action = ai.choose_action(&game);
        assert!(matches!(action, TurnAction::PlaceTile(_)), "{:?}", action);
        assert_eq!(game.take_turn(action), Ok(false));
    }

    #[test]
    fn smoke_full_game() {
        let mut game = make_game();
        let ai = create_agent_by_index(0);
        loop {
            let action = ai.choose_action(&game);
            if game.take_turn(action).unwrap() {
                break;
            }
        }
        // Check that asking for an action at the end of game is valid.
        let action = ai.choose_action(&game);
        assert!(matches!(action, TurnAction::PlaceTile(0)), "{:?}", action);
    }

    #[test]
    fn all_agents_complete_full_games_cleanly() {
        for num_players in [2, 4, 6] {
            for agent_idx in 0..NUM_AGENTS {
                let mut game = make_game_with_players(num_players);
                let ai = create_agent_by_index(agent_idx);
                let mut steps = 0;
                loop {
                    let action = ai.choose_action(&game);
                    steps += 1;
                    assert!(
                        steps < 5000,
                        "Agent {agent_idx} did not terminate in {num_players}p game"
                    );
                    if game.take_turn(action).unwrap() {
                        break;
                    }
                }
                assert!(matches!(ai.choose_action(&game), TurnAction::PlaceTile(0)));
            }
        }
    }

    #[test]
    fn random_agent_buys_with_exact_cash_and_skips_unaffordable() {
        let mut game = make_game();
        game.players[0].cash = 200;
        game.turn_state.player = 0;
        let mut board_json: serde_json::Value = serde_json::to_value(&game.board).unwrap();
        board_json["chain_sizes"] = serde_json::json!([2, 0, 0, 0, 0, 0, 0]);
        game.board = serde_json::from_value(board_json).unwrap();
        game.turn_state.phase = TurnPhase::BuyStock([1, 0, 0, 0, 0, 0, 0]);

        let ai = create_agent_by_index(0);
        let action = ai.choose_action(&game);
        assert!(
            matches!(action, TurnAction::BuyStock([1, 0, 0, 0, 0, 0, 0])),
            "Expected agent to buy 1 share with exact cash, got {action:?}"
        );

        // Cash = $600; 1 share each of chains costing $200, $400, $400.
        game.players[0].cash = 600;
        let mut board_json: serde_json::Value = serde_json::to_value(&game.board).unwrap();
        board_json["chain_sizes"] = serde_json::json!([2, 0, 3, 3, 0, 0, 0]);
        game.board = serde_json::from_value(board_json).unwrap();
        game.turn_state.phase = TurnPhase::BuyStock([1, 0, 1, 1, 0, 0, 0]);

        for _ in 0..30 {
            let action = ai.choose_action(&game);
            let TurnAction::BuyStock(order) = action else {
                panic!("Expected BuyStock, got {action:?}");
            };
            assert_eq!(order.iter().sum::<usize>(), 2, "order={order:?}");
            assert_eq!(order[0], 1, "order={order:?}");
        }
    }

    #[test]
    fn personalities_show_distinct_choices() {
        // Test CreateChain: Speculator prefers Tier 1 (cheap), Tycoon prefers Tier 3 (luxury).
        let mut game = make_game();
        game.turn_state.player = 0;
        let all_chains: Vec<usize> = (0..MAX_NUM_CHAINS).collect();
        let tile = game.players[0].tiles[0];
        game.turn_state.phase = TurnPhase::CreateChain(tile, all_chains);

        let TurnAction::CreateChain(spec_c) = SpeculatorAgent.choose_action(&game) else {
            panic!("Expected CreateChain");
        };
        let TurnAction::CreateChain(tycoon_c) = TycoonAgent.choose_action(&game) else {
            panic!("Expected CreateChain");
        };
        assert_eq!(chain_tier(spec_c), 0, "Speculator should pick cheap Tier 1");
        assert_eq!(chain_tier(tycoon_c), 2, "Tycoon should pick luxury Tier 3");

        // Test ResolveMerger: loser=$400 (size 4, tier 0), winner=$600 (size 6, tier 0).
        // 2:1 trade = $600 stock vs $800 cash: Builder trades, Banker snipes minority or sells,
        // Speculator keeps some shares early game.
        let mut board_json: serde_json::Value = serde_json::to_value(&game.board).unwrap();
        board_json["chain_sizes"] = serde_json::json!([4, 6, 0, 0, 0, 0, 0]);
        game.board = serde_json::from_value(board_json).unwrap();
        game.players[0].stocks[0] = 4;
        game.players[1].stocks[1] = 10; // opponent already locked winner
        game.turn_state.phase = TurnPhase::ResolveMerger(1, vec![0], 0);

        let TurnAction::ResolveMerger(b_sell, b_trade) = BuilderAgent.choose_action(&game) else {
            panic!("Expected ResolveMerger");
        };
        assert_eq!((b_sell, b_trade), (0, 4), "Builder should max-trade");

        // Banker snipes 1 winner share (trade 2) to steal the $3000 minority bonus, and sells the rest!
        let TurnAction::ResolveMerger(bk_sell, bk_trade) = BankerAgent.choose_action(&game) else {
            panic!("Expected ResolveMerger");
        };
        assert_eq!(
            (bk_sell, bk_trade),
            (2, 2),
            "Banker should trade 2 for 1-share minority snipe and sell the remaining 2"
        );

        // Once Banker already holds minority (and opponent locked majority), Banker sells all 4.
        game.players[0].stocks[1] = 1;
        let TurnAction::ResolveMerger(bk_sell2, bk_trade2) = BankerAgent.choose_action(&game)
        else {
            panic!("Expected ResolveMerger");
        };
        assert_eq!(
            (bk_sell2, bk_trade2),
            (4, 0),
            "Banker should sell all when 2:1 trade loses cash and flips no bonus"
        );
        game.players[0].stocks[1] = 0;

        let TurnAction::ResolveMerger(sp_sell, sp_trade) = SpeculatorAgent.choose_action(&game)
        else {
            panic!("Expected ResolveMerger");
        };
        assert!(
            sp_sell + sp_trade < 4,
            "Speculator should keep some shares early game: sell={sp_sell}, trade={sp_trade}"
        );
    }

    #[test]
    fn strategist_triggers_winning_endgame_and_avoids_losing_endgame() {
        let mut game = make_game();
        game.turn_state.player = 0;
        let mut board_json: serde_json::Value = serde_json::to_value(&game.board).unwrap();
        let mut grid = vec![vec![0u8; 12]; 9];
        // Chain 0 of size 10 at (0,0); tile (0,1) makes it safe (size 11) -> ends game!
        grid[0][0] = 2; // Chain0
        board_json["grid"] = serde_json::json!(grid);
        board_json["chain_sizes"] = serde_json::json!([10, 0, 0, 0, 0, 0, 0]);
        game.board = serde_json::from_value(board_json).unwrap();

        // Tile 0 = (0,1) triggers endgame; Tile 1 = (8,11) is a safe lone hotel.
        game.players[0].tiles =
            serde_json::from_value(serde_json::json!([[0, 1], [8, 11]])).unwrap();
        game.turn_state.phase = TurnPhase::PlaceTile(vec![0, 1]);

        // Case 1: Player 0 is winning -> Strategist MUST play tile 0 to win now!
        game.players[0].stocks[0] = 5;
        game.players[1].stocks[0] = 1;
        assert!(matches!(
            StrategistAgent.choose_action(&game),
            TurnAction::PlaceTile(0)
        ));

        // Case 2: Player 0 is losing -> Strategist MUST avoid tile 0!
        game.players[0].stocks[0] = 1;
        game.players[1].stocks[0] = 5;
        assert!(matches!(
            StrategistAgent.choose_action(&game),
            TurnAction::PlaceTile(1)
        ));
    }

    #[test]
    fn strategist_holds_sole_merger_tile_to_buy_first() {
        // Chain 0 (size 2, $200) at (0,0)-(1,0) and Chain 1 (size 6, $600) at (0,2)-(5,2).
        // The ONLY empty cell that merges Chain 0 into Chain 1 is (0,1) — wait, (1,1) also merges!
        // Put Chain 0 at (0,0)-(0,1) and Chain 1 at (0,3)-(0,8) so ONLY (0,2) merges them!
        let mut game = make_game();
        game.turn_state.player = 0;
        let mut board_json: serde_json::Value = serde_json::to_value(&game.board).unwrap();
        let mut grid = vec![vec![0u8; 12]; 9];
        grid[0][0] = 2; // Chain0
        grid[0][1] = 2; // Chain0
        grid[0][3..9].fill(3); // Chain1 (size 6)
        board_json["grid"] = serde_json::json!(grid);
        board_json["chain_sizes"] = serde_json::json!([2, 6, 0, 0, 0, 0, 0]);
        game.board = serde_json::from_value(board_json).unwrap();

        // Spatial scan confirms (0,2) is the sole merge trigger for Chain 0.
        let metrics = game.board.spatial_metrics();
        assert_eq!(metrics.merge_loser_triggers[0], 1);

        // Opponent has 2 shares of Chain 0, Player 0 has 1 share + $6000 cash.
        // Tile 0 = (0,2) merges now (giving Player 0 only minority = $1000 vs opp $2000).
        // Tile 1 = (8,11) waits 1 turn so Player 0 can buy 3 cheap shares ($600) to steal
        // majority ($2000) and then merge next turn!
        game.players[0].stocks[0] = 1;
        game.players[1].stocks[0] = 2;
        game.players[0].tiles =
            serde_json::from_value(serde_json::json!([[0, 2], [8, 11]])).unwrap();
        game.turn_state.phase = TurnPhase::PlaceTile(vec![0, 1]);

        assert!(
            matches!(
                StrategistAgent.choose_action(&game),
                TurnAction::PlaceTile(1)
            ),
            "Strategist should hold sole merger tile to buy Chain 0 shares first"
        );
    }

    #[test]
    fn opponent_threat_weights_prioritize_leader() {
        let mut game = make_game_with_players(4);
        game.players[0].cash = 10_000;
        game.players[1].cash = 25_000; // Leading rival
        game.players[2].cash = 15_000; // Mid rival
        game.players[3].cash = 2_000; // Trailing rival
        let weights = opponent_threat_weights(&game, 0);
        assert_eq!(weights[0], 0.0);
        assert!((weights[1] - 1.0).abs() < 1e-9);
        assert!(weights[1] > weights[2] && weights[2] > weights[3]);
        assert!(weights[3] >= 0.35);
    }
}
