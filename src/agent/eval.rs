use std::ops::{Deref, DerefMut};

use crate::game::{
    BUY_LIMIT, GameState, MAX_NUM_CHAINS, SAFE_CHAIN_SIZE, TileEffect, calculate_bonuses_into,
    chain_stock_price, is_endgame_sizes,
};

const STACK_PLAYERS: usize = 8;

/// Stack-backed per-player buffer avoiding heap allocations for normal 2..=6 player games.
pub(super) enum PlayerBuf<T: Copy> {
    Stack([T; STACK_PLAYERS], usize),
    Heap(Vec<T>),
}

impl<T: Copy> PlayerBuf<T> {
    pub(super) fn filled(len: usize, val: T) -> Self {
        if len <= STACK_PLAYERS {
            Self::Stack([val; STACK_PLAYERS], len)
        } else {
            Self::Heap(vec![val; len])
        }
    }
}

impl<T: Copy> Deref for PlayerBuf<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        match self {
            Self::Stack(arr, len) => &arr[..*len],
            Self::Heap(vec) => vec,
        }
    }
}

impl<T: Copy> DerefMut for PlayerBuf<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        match self {
            Self::Stack(arr, len) => &mut arr[..*len],
            Self::Heap(vec) => vec,
        }
    }
}

/// Price tier of a chain: 0 (cheap: +$0), 1 (medium: +$100), 2 (luxury: +$200).
pub(super) fn chain_tier(chain_idx: usize) -> usize {
    match chain_idx {
        0..=1 => 0,
        2..=4 => 1,
        _ => 2,
    }
}

/// Rough game progress in `[0.0, 1.0]` based only on public board/deck-count info.
pub(super) fn game_progress(game: &GameState) -> f64 {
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
pub(super) fn bonuses_with_delta(
    game: &GameState,
    chain_idx: usize,
    stock_price: usize,
    player_idx: usize,
    delta_shares: usize,
) -> PlayerBuf<usize> {
    let n = game.players.len();
    let mut counts = PlayerBuf::filled(n, 0);
    for (i, p) in game.players.iter().enumerate() {
        counts[i] = p.stocks[chain_idx];
    }
    counts[player_idx] += delta_shares;
    let mut bonuses = PlayerBuf::filled(n, 0);
    calculate_bonuses_into(&counts, stock_price, &mut bonuses);
    bonuses
}

/// Relative margin of `me` versus the strongest opponent in `values`.
pub(super) fn margin_vs_best_opponent(values: &[usize], me: usize) -> f64 {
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
pub(super) fn projected_values(
    game: &GameState,
    sizes: &[usize; MAX_NUM_CHAINS],
) -> PlayerBuf<usize> {
    let n = game.players.len();
    let mut values = PlayerBuf::filled(n, 0);
    for (i, p) in game.players.iter().enumerate() {
        values[i] = p.cash;
    }
    let mut counts = PlayerBuf::filled(n, 0);
    let mut bonuses = PlayerBuf::filled(n, 0);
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

/// Compute post-merger chain sizes when `winner` absorbs all other chains in `chains`.
pub(super) fn merged_chain_sizes(
    sizes: &[usize; MAX_NUM_CHAINS],
    winner: usize,
    chains: &[usize],
    added_hotels: usize,
) -> [usize; MAX_NUM_CHAINS] {
    let mut next = *sizes;
    let mut winner_size = sizes[winner] + added_hotels;
    for &c in chains {
        if c != winner {
            winner_size += sizes[c];
            next[c] = 0;
        }
    }
    next[winner] = winner_size;
    next
}

/// Maximum weighted opponent stock count in `chain`.
pub(super) fn max_weighted_opp_stocks(
    game: &GameState,
    me: usize,
    chain: usize,
    opp_weights: &[f64],
) -> f64 {
    game.players
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != me)
        .map(|(i, p)| opp_weights[i] * p.stocks[chain] as f64)
        .fold(0.0_f64, f64::max)
}

/// Summary of `me`'s share position relative to opponents in a single chain.
pub(super) struct ChainPosition {
    pub(super) my_shares: usize,
    pub(super) opp_best: usize,
    pub(super) opp_second: usize,
    pub(super) market: usize,
    pub(super) price: usize,
    pub(super) size: usize,
}

impl ChainPosition {
    pub(super) fn analyze(game: &GameState, me: usize, chain: usize) -> Self {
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

    pub(super) fn is_safe(&self) -> bool {
        self.size >= SAFE_CHAIN_SIZE
    }

    pub(super) fn is_locked_majority(&self, shares: usize) -> bool {
        shares > self.opp_best + self.market
    }

    pub(super) fn opp_locked_majority(&self, shares: usize) -> bool {
        self.opp_best > shares + self.market
    }

    pub(super) fn opp_locked_second(&self, shares: usize) -> bool {
        self.opp_second > shares + self.market
    }
}

/// Per-chain synergy computed solely from `me`'s own tiles in hand.
pub(super) struct HandSynergy {
    /// Positive if my hand can trigger a merger where chain `c` is a loser.
    pub(super) merge_loser: [f64; MAX_NUM_CHAINS],
    /// Positive if my hand can grow chain `c` (especially crossing a price tier or becoming safe).
    pub(super) grow: [f64; MAX_NUM_CHAINS],
    /// True if my hand contains at least one tile that can found a new chain.
    pub(super) can_found: bool,
}

pub(super) fn analyze_hand_synergy(game: &GameState, me: usize) -> HandSynergy {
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

/// Enumerate every legal `[usize; MAX_NUM_CHAINS]` buy order of `0..=BUY_LIMIT` shares
/// for hypothetical `sizes`, `market`, and `cash`, returning `(best_order, best_score)`.
pub(super) fn best_buy_order_for<F>(
    sizes: &[usize; MAX_NUM_CHAINS],
    market: &[usize; MAX_NUM_CHAINS],
    cash: usize,
    mut score_fn: F,
) -> ([usize; MAX_NUM_CHAINS], f64)
where
    F: FnMut(&[usize; MAX_NUM_CHAINS], usize) -> f64,
{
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
        market: &[usize; MAX_NUM_CHAINS],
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
            if order[c] < market[c] && cost + price <= cash {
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
                    market,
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
        market,
        &mut order,
        &mut best_order,
        &mut best_score,
        &mut score_fn,
    );
    (best_order, best_score)
}

/// Convenience wrapper over `best_buy_order_for` using the current board's chain sizes.
pub(super) fn best_buy_order<F>(
    game: &GameState,
    buyable: &[usize; MAX_NUM_CHAINS],
    cash: usize,
    score_fn: F,
) -> [usize; MAX_NUM_CHAINS]
where
    F: FnMut(&[usize; MAX_NUM_CHAINS], usize) -> f64,
{
    best_buy_order_for(game.board.chain_sizes(), buyable, cash, score_fn).0
}

/// Enumerate every legal `(sell, trade)` disposal of `loser_shares` and pick the best.
pub(super) fn best_merger_disposal<F>(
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

/// Per-opponent threat weights based on overall projected net worth.
/// The leading rival gets weight `1.0`; players far behind are discounted (floor `0.35`).
pub(super) fn opponent_threat_weights(game: &GameState, me: usize) -> PlayerBuf<f64> {
    let n = game.players.len();
    let mut weights = PlayerBuf::filled(n, 1.0);
    if n <= 2 {
        weights[me] = 0.0;
        return weights;
    }
    let vals = projected_values(game, game.board.chain_sizes());
    let max_opp = vals
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != me)
        .map(|(_, &v)| v)
        .max()
        .unwrap_or(0) as f64;
    for i in 0..n {
        if i == me {
            weights[i] = 0.0;
        } else {
            let gap = (max_opp - vals[i] as f64).max(0.0);
            weights[i] = (1.0 / (1.0 + gap / 8000.0)).max(0.35);
        }
    }
    weights
}

/// Bonus swing (self gain + `opp_weight` * reduction in best opponent's bonus) when `me` adds `extra` shares.
pub(super) fn relative_bonus_swing(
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

/// Leader-weighted bonus swing when `me` changes share count in `chain` from `base_my_shares`
/// to `base_my_shares + extra`.
pub(super) fn weighted_bonus_swing(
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
    let mut counts = PlayerBuf::filled(n, 0);
    for (i, p) in game.players.iter().enumerate() {
        counts[i] = p.stocks[chain];
    }
    counts[me] = base_my_shares;
    let mut before = PlayerBuf::filled(n, 0);
    calculate_bonuses_into(&counts, stock_price, &mut before);

    counts[me] = base_my_shares + extra;
    let mut after = PlayerBuf::filled(n, 0);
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

/// Evaluate post-merger net swing for `me` if `winner` absorbs all other chains in `merging_chains`,
/// weighting each opponent by `opp_weights`, and also return `me`'s immediate cash bonus.
pub(super) fn eval_merger_winner_weighted(
    game: &GameState,
    me: usize,
    winner: usize,
    merging_chains: &[usize],
    added_hotels: usize,
    opp_weights: &[f64],
) -> (f64, usize) {
    let sizes = game.board.chain_sizes();
    let n = game.players.len();
    let mut winner_new_size = sizes[winner] + added_hotels;
    let mut my_gain = 0.0;
    let mut my_cash_bonus = 0usize;
    let mut opp_gains = PlayerBuf::filled(n, 0.0);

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
        0.78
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

/// Convenience wrapper over `eval_merger_winner_weighted` with uniform opponent weighting.
pub(super) fn eval_merger_winner(
    game: &GameState,
    me: usize,
    winner: usize,
    merging_chains: &[usize],
    added_hotels: usize,
    opp_weight: f64,
) -> f64 {
    let weights = PlayerBuf::filled(game.players.len(), opp_weight);
    eval_merger_winner_weighted(game, me, winner, merging_chains, added_hotels, &weights).0
}

/// Evaluate the endgame impact if a tile results in `next_sizes`.
pub(super) fn endgame_score_adjustment(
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
        50_000.0 + margin
    } else {
        -50_000.0 + margin
    }
}

/// Pick the element of `items` maximizing `score_fn`.
pub(super) fn pick_best<F>(items: &[usize], mut score_fn: F) -> usize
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
