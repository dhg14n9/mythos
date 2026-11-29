use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use crate::board::board::Board;
use crate::movepicker::{see, MovePicker};
use crate::nnue;
use crate::nnue::accumulator::{king_context, AccState, Delta, FinnyTable};
use crate::nnue::NETWORK;
use crate::nnue::network::push;
use crate::tables::{BoundType, CONT_CORR_PAIRS, CONT_LEN, CONT_OFFSET, ContKey, MAX_CORR, MAX_PLY, ThreadData, TransTable};
use crate::tunables::*;
use crate::types::{Color, Move, MoveList, PieceType, Score, Square};

const TC_NODE_CHECK: u64 = 2048;

#[repr(align(64))]
struct Slot(AtomicU64);

pub struct NodeCounter(Box<[Slot]>);

impl NodeCounter {
    pub fn new(threads: usize) -> Self {
        Self((0..threads.max(1)).map(|_| Slot(AtomicU64::new(0))).collect())
    }

    pub fn store(&self, id: usize, nodes: u64) {
        self.0[id].0.store(nodes, Ordering::Relaxed);
    }

    pub fn total(&self) -> u64 {
        self.0.iter().map(|s| s.0.load(Ordering::Relaxed)).sum()
    }
}
const TREND_LEN: usize = 6;
const TREND_CLAMP: i32 = 1000;

struct StableTracker {
    mv: Move,
    stable_iteration: usize,
    scores: [i32; TREND_LEN],
    count: usize
}

impl StableTracker {
    pub fn new() -> Self {
        Self {
            mv: Move::NULL,
            stable_iteration: 0,
            scores: [0; TREND_LEN],
            count: 0
        }
    }

    fn push_score(&mut self, score: i32) {
        self.scores[self.count % TREND_LEN] = score.clamp(-TREND_CLAMP, TREND_CLAMP);
        self.count += 1;
    }

    fn trend(&self) -> f32 {
        if self.count < TREND_LEN {
            return 1.0;
        }

        let a = [tm_trend_a0(), tm_trend_a1(), tm_trend_a2(), tm_trend_a3(), tm_trend_a4()];
        let a5 = -a.iter().sum::<i32>();
        let weights = [a[0], a[1], a[2], a[3], a[4], a5];

        let oldest = self.count % TREND_LEN;
        let sum: i64 = (0..TREND_LEN)
            .map(|i| weights[i] as i64 * self.scores[(oldest + i) % TREND_LEN] as i64)
            .sum();

        let lo = tm_trend_lo() as f32 / 100.0;
        let hi = tm_trend_hi() as f32 / 100.0;
        (-(sum as f32) / 10000.0).exp2().clamp(lo, hi.max(lo))
    }

    fn extension(&self) -> f32 {
        let base = tm_stab_base() as f32 / 100.0;
        let step = tm_stab_step() as f32 / 100.0;
        let min  = tm_stab_min()  as f32 / 100.0;

        (base - step * self.stable_iteration as f32).max(min)
    }

    pub fn update(&mut self, mv: Move, score: i32, depth: usize, tc: &mut TimeControl, best_node: u64, all_node: u64) {
        self.push_score(score);

        if mv == self.mv {
            self.stable_iteration += 1;
        } else {
            self.mv = mv;
            self.stable_iteration = 0;
        }

        if tc.soft_base != Duration::MAX  && depth > tm_stab_min_depth() as usize {
            let frac = best_node as f32 / all_node as f32;
            let factor = (tm_node_base() as f32 / 100f32 - frac) * tm_node_scale() as f32 / 100f32;

            tc.soft_lim = tc.soft_base.mul_f32(self.extension() * factor * self.trend()).min(tc.hard_lim);
        }
    }
}

pub struct PvTable {
    table: Box<[[Move; MAX_PLY + 1]]>,
    len: [usize; MAX_PLY + 1]
}

impl PvTable {
    pub fn new() -> Self {
        Self {
            table: vec![[Move::NULL; MAX_PLY + 1]; MAX_PLY + 1].into_boxed_slice(),
            len: [0; MAX_PLY + 1]
        }
    }

    pub fn clear(&mut self, ply: usize) {
        self.len[ply] = 0
    }

    pub fn update(&mut self, ply: usize, mv: Move) {
        self.table[ply][0] = mv;
        self.len[ply] = self.len[ply + 1] + 1;
        for i in 0..self.len[ply + 1] {
            self.table[ply][i + 1] = self.table[ply + 1][i]
        }
    }

    pub fn get_line(&self, ply: usize) -> &[Move] {
        &self.table[ply][..self.len[ply]]
    }
}


pub struct Clock {
    start: Instant,
    began: AtomicU64,
}

impl Clock {
    const PONDERING: u64 = u64::MAX;

    pub fn new(start: Instant, pondering: bool) -> Self {
        Self { start, began: AtomicU64::new(if pondering { Self::PONDERING } else { 0 }) }
    }

    pub fn is_pondering(&self) -> bool {
        self.began.load(Ordering::Relaxed) == Self::PONDERING
    }

    pub fn ponderhit(&self) {
        let now = self.start.elapsed().as_micros() as u64;
        let _ = self.began.compare_exchange(Self::PONDERING, now, Ordering::Relaxed, Ordering::Relaxed);
    }

    pub fn elapsed(&self) -> Duration {
        match self.began.load(Ordering::Relaxed) {
            Self::PONDERING => Duration::ZERO,
            us => self.start.elapsed().saturating_sub(Duration::from_micros(us)),
        }
    }
}

pub struct TimeControl {
    pub stop: Arc<AtomicBool>,
    pub clock: Arc<Clock>,
    pub start: Instant,
    pub soft_lim: Duration,
    pub hard_lim: Duration,
    pub soft_base: Duration,
    pub hard_node: u64,
    pub soft_node: u64
}

impl TimeControl {
    pub fn infinite() -> Self {
        let start = Instant::now();
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            clock: Arc::new(Clock::new(start, false)),
            start,
            soft_lim: Duration::MAX,
            hard_lim: Duration::MAX,
            soft_base: Duration::MAX,
            hard_node: u64::MAX,
            soft_node: u64::MAX
        }
    }
}

const LN: [i32; 256] = {
    let mut table = [0; 256];
    let mut x = 1;
    while x < 256 {
        table[x] = (1024.0 * ln(x as f64) + 0.5) as i32;
        x += 1;
    }
    table
};

const fn ln(x: f64) -> f64 {
    let mut m = x;
    let mut k = 0.0;
    while m >= 2.0 { m /= 2.0; k += 1.0; }
    let t = (m - 1.0) / (m + 1.0);
    let (mut sum, mut pow, mut n) = (0.0, t, 1.0);
    while n < 40.0 { sum += pow / n; pow *= t * t; n += 2.0; }
    2.0 * sum + k * std::f64::consts::LN_2
}

pub struct Search {
    pub time_control: TimeControl,
    pub nodes: u64,
    pub stopped: bool,
    pub silent: bool,
    pub trans_table: TransTable,
    pub thread_data: ThreadData,
    pub root_depth: usize,
    pub pv_table: PvTable,
    pub cont_stack: Box<[Option<ContKey>; MAX_PLY]>,
    pub root_best_move: Move,
    pub ponder_move: Move, 
    pub accumulator_stack: Box<[AccState; MAX_PLY]>,
    pub finny_table: FinnyTable,
    pub excluded: Box<[Move; MAX_PLY]>,
    pub eval_ply: Box<[i32; MAX_PLY]>,
    pub node_counter: Box<[[u64; Square::NUM]; Square::NUM]>, // index 0 0 will store the total node count that the search used
    pub shared_nodes: Arc<NodeCounter>,
    pub thread_id: usize,
}

impl Search {
    pub fn new(time_control: TimeControl, trans_table: TransTable, thread_data: ThreadData) -> Self {
        Self {
            time_control,
            nodes: 0,
            stopped: false,
            silent: false,
            trans_table,
            thread_data,
            root_depth: 0,
            pv_table: PvTable::new(),
            cont_stack: Box::from([None; MAX_PLY]),
            root_best_move: Move::NULL,
            ponder_move: Move::NULL,
            accumulator_stack: Box::from([AccState::empty(); MAX_PLY]),
            finny_table: FinnyTable::new(&NETWORK),
            excluded: Box::from([Move::NULL; MAX_PLY]),
            eval_ply: Box::from([Score::NONE; MAX_PLY]),
            node_counter: Box::from([[0; Square::NUM]; Square::NUM]),
            shared_nodes: Arc::new(NodeCounter::new(1)),
            thread_id: 0,
        }
    }

    fn should_stop(&mut self) -> bool {
        if self.stopped {
            return true;
        }
        if self.nodes >= self.time_control.hard_node {
            self.stopped = true;
            return true;
        }
        if self.nodes & (TC_NODE_CHECK - 1) == 0 {
            self.shared_nodes.store(self.thread_id, self.nodes);
            if self.time_control.stop.load(Ordering::Relaxed) || (self.time_control.clock.elapsed() > self.time_control.hard_lim) {
                self.stopped = true;
            }
        }
        self.stopped
    }

    pub fn qsearch<const PV: bool>(
        &mut self,
        board: &mut Board,
        mut alpha: i32,
        beta: i32,
        ply: usize
    ) -> i32 {
        self.nodes += 1;
        self.pv_table.clear(ply);

        if self.should_stop() {
            return 0; // search cancelled
        }

        let in_check = board.is_check();

        let tt_hit = self.trans_table.probe(board.hash());
        let mut tt_move = Move::NULL;
        let mut tt_score = Score::NONE;
        let mut tt_depth = 0;
        let mut tt_bound = BoundType::Upper;
        let mut tt_eval = Score::NONE;
        let mut tt_pv = PV;
        if let Some(hit) = tt_hit {
            tt_move = hit.mv;
            tt_score = Score::from_tt(hit.score, ply);
            tt_depth = hit.depth;
            tt_bound = hit.bound;
            tt_eval = hit.eval;
            tt_pv = tt_pv || hit.pv; 

            let cut = match tt_bound {
                BoundType::Exact => true,
                BoundType::Lower => tt_score >= beta,
                BoundType::Upper => tt_score <= alpha
            };
            if !PV && cut {
                return tt_score;
            }

        }

        let raw_eval = if in_check { Score::NONE } else if tt_eval != Score::NONE { tt_eval } else { nnue::eval(board, &mut self.accumulator_stack, ply) };
        let static_eval = if in_check { -Score::INF } else { self.corrected_eval(board, raw_eval, ply) };

        if ply >= MAX_PLY - 1 {
            return nnue::eval(board, &mut self.accumulator_stack, ply);
        }


        let mut best = -Score::MAX;
        let mut best_move = Move::NULL;

        if !in_check {
            use BoundType::{Upper, Lower, Exact};

            best = if tt_score == Score::NONE {
                static_eval
            } else if tt_bound == Exact ||
                (tt_bound == Lower && tt_score > static_eval) ||
                (tt_bound == Upper && tt_score < static_eval)
            {
                tt_score
            } else {
                static_eval
            };

            if best >= beta {
                return best;
            }
            alpha = alpha.max(best);
        }

        let mut move_picker = MovePicker::new(tt_move);
        move_picker.gen_move(board, true);

        if in_check {
            let prev = self.cont_keys(ply);
            move_picker.score_quiet(&board, &self.thread_data, ply, prev);
        }
        move_picker.score_noisy(board, &self.thread_data);

        if in_check && move_picker.terminal() {
            return Score::mated_in(ply);
        }

        while let Some(mv) = move_picker.next(board) {

            // see pruning
            if !in_check && !mv.is_promotion() && move_picker.is_bad() {
                continue;
            }

            self.cont_stack[ply] = Some(ContKey { piece: board.piece_at(mv.from()), square: mv.to(), in_check });

            let delta = Delta::new(board, mv);

            board.make_move(mv);
            self.trans_table.prefetch(board.hash());

            push(&NETWORK, board, &mut self.accumulator_stack[ply + 1], &delta, &mut self.finny_table);

            let score = -self.qsearch::<PV>(board, -beta, -alpha, ply + 1);
            board.unmake_move(mv);
            best = best.max(score);

            if best > alpha {
                alpha = best;
                best_move = mv;

                if PV {
                    self.pv_table.update(ply, mv);
                }
            }

            if alpha >= beta {
                break;
            };
        }

        let bound = if best >= beta { BoundType::Lower } else { BoundType::Upper };

        if !self.stopped {
            self.trans_table.store(board.hash(), Score::to_tt(best, ply), best_move, 0, bound, raw_eval, tt_pv);
        }

        best
    }


    pub fn negamax<const ROOT: bool, const PV: bool>(
        &mut self,
        board: &mut Board,
        depth: usize,
        mut alpha: i32,
        mut beta: i32,
        ply: usize,
        allow_null: bool,
        cut_node: bool
    ) -> i32 {
        debug_assert!(!ROOT || (PV && ply == 0));
        debug_assert!(!PV || !cut_node);

        self.nodes += 1;
        self.pv_table.clear(ply);

        if ply >= MAX_PLY - 1 {
            return nnue::eval(board, &mut self.accumulator_stack, ply);
        }

        if ROOT {
            self.root_best_move = Move::NULL;
        }

        if self.should_stop() {
            return 0; // search cancelled
        }

        if ply > 0 && board.is_draw(ply) {
            return Score::ZERO;
        }

        if ply > 0 {
            alpha = alpha.max(Score::mated_in(ply));
            beta = beta.min(Score::mate_in(ply + 1));
            if alpha >= beta {
                return alpha;
            }
        }

        if !ROOT && alpha < Score::ZERO && board.upcoming_reps(ply) { 
            alpha = Score::ZERO; 
            if alpha >= beta { 
                return alpha; 
            }
        }

        let excluded_move = self.excluded[ply];
        let in_check = board.is_check();

        let tt_hit = self.trans_table.probe(board.hash());
        let mut tt_move = Move::NULL;
        let mut tt_score = Score::NONE;
        let mut tt_depth = 0;
        let mut tt_bound = BoundType::Upper;
        let mut tt_eval = Score::NONE;
        let mut tt_pv = PV;
        if let Some(hit) = tt_hit {
            tt_move = hit.mv;
            tt_score = Score::from_tt(hit.score, ply);
            tt_depth = hit.depth;
            tt_bound = hit.bound;
            tt_eval = hit.eval;
            tt_pv = tt_pv || hit.pv; 
            if tt_depth >= depth && !PV && excluded_move.is_null() {
                let cut = match tt_bound {
                    BoundType::Exact => true,
                    BoundType::Lower => tt_score >= beta,
                    BoundType::Upper => tt_score <= alpha
                };
                if cut {
                    return tt_score;
                }
            }
        }

        if depth == 0 {
            return self.qsearch::<PV>(board, alpha, beta, ply);
        };

        let stm = board.stm();
        let raw_eval = if in_check { Score::NONE } else if tt_eval != Score::NONE { tt_eval } else { nnue::eval(board, &mut self.accumulator_stack, ply) };
        let static_eval = if in_check { -Score::INF } else { self.corrected_eval(board, raw_eval, ply) };

        self.eval_ply[ply] = if in_check { Score::NONE } else { static_eval };

        let improvement = if in_check
        { 0 }
        else if ply >= 2 && self.eval_ply[ply - 2] != Score::NONE {
            static_eval - self.eval_ply[ply - 2]
        } else if ply >= 4 && self.eval_ply[ply - 4] != Score::NONE {
            (static_eval - self.eval_ply[ply - 4]) * 2 / 3
        } else { 0 };

        let improving = !in_check && improvement >= improving_threshold();

        let depth = if Self::should_iir(ROOT, depth, tt_move) {
            depth - Self::iir_reduction(depth)
        } else { depth };

        // temporary, havent sprt-ed
        if Self::should_razor(PV, in_check, static_eval, alpha, depth, tt_move, tt_bound) {
            return self.qsearch::<false>(board, alpha, beta, ply);
        }

        if !ROOT && allow_null && self.should_nmp(beta, depth, board, static_eval) {
            self.cont_stack[ply] = None;

            board.make_null_move();
            self.accumulator_stack[ply + 1].delta = Delta::empty();
            self.accumulator_stack[ply + 1].computed = [false; 2];
            self.accumulator_stack[ply + 1].mirror = self.accumulator_stack[ply].mirror;
            self.accumulator_stack[ply + 1].bucket = self.accumulator_stack[ply].bucket;


            let score = -self.negamax::<false, false>(
                board,
                (depth - 1).saturating_sub(Self::nmp_reduction(depth)),
                -beta,
                -beta + 1,
                ply + 1,
                false,
                !cut_node
            );
            board.unmake_null_move();

            if score >= beta {
                return score
            }
        }

        let rfp_margin = Self::rfp_margin(depth, improving);

        if !ROOT && self.should_rfp(board, beta, depth) && static_eval > beta + rfp_margin {
            return static_eval
        }

        let pc_beta = beta + probcut_margin() - (improving as i32) * probcut_improving(); 
        if Search::should_probcut(PV, in_check, depth, excluded_move, beta, tt_hit.is_some(), tt_depth, tt_score, pc_beta) { 
            let pc_depth = depth.saturating_sub(probcut_reduction() as usize).max(1); 
            let mut pc_picker = MovePicker::new(tt_move); 
            pc_picker.gen_move(board, true);
            pc_picker.score_noisy(board, &self.thread_data);

            while let Some(mv) = pc_picker.next(board) { 
                if pc_picker.is_bad() { break; }
                if !see(board, mv, pc_beta - static_eval) { continue; }

                self.cont_stack[ply] = Some(ContKey { piece: board.piece_at(mv.from()), square: mv.to(), in_check }); 
                let delta = Delta::new(board, mv); 
                
                board.make_move(mv);
                self.trans_table.prefetch(board.hash());
                push(&NETWORK, board, &mut self.accumulator_stack[ply + 1], &delta, &mut self.finny_table);

                let mut score = -self.qsearch::<false >(board, -pc_beta, -pc_beta + 1, ply + 1); 
                if score >= pc_beta { 
                    score = -self.negamax::<false, false>(board, pc_depth - 1, -pc_beta, -pc_beta + 1, ply + 1, true, !cut_node)
                }
                board.unmake_move(mv);

                if self.stopped { return 0; }
                if score >= pc_beta { 
                    self.trans_table.store(board.hash(), Score::to_tt(score, ply), mv, pc_depth, BoundType::Lower, raw_eval, tt_pv);

                    return score;
                }
            }

        }

        let mut best = -Score::MAX;
        let mut best_move = Move::NULL;

        // quiets that didn't cut off, for malus
        let mut failure: [Move; 32] = [Move::NULL; 32];
        let mut n_failed: usize = 0;

        let mut noisy_failure: [Move; 32] = [Move::NULL; 32];
        let mut n_noisy_failed: usize = 0;

        let mut move_picker = MovePicker::new(tt_move);
        move_picker.gen_move(board, false);

        let prev_keys: [Option<ContKey>; CONT_LEN] = self.cont_keys(ply);
        move_picker.score_quiet(&board, &self.thread_data, ply, prev_keys);
        move_picker.score_noisy(board, &self.thread_data);

        if move_picker.terminal() {
            return if in_check { Score::mated_in(ply) } else { Score::ZERO };
        }

        let alpha_orig = alpha;
        let mut i = 0; // move num in move ordering

        let killers = self.thread_data.killer.probe(ply);

        while let Some(mv) = move_picker.next(board) {

            if mv == excluded_move { continue; }

            let mut extension: i32 = 0;

            if !ROOT
                && excluded_move.is_null()
                && mv == tt_move
                && depth >= 8
                && tt_depth + 3 >= depth
                && tt_bound != BoundType::Upper
                && !Score::is_mate(tt_score)
            {
                let s_beta = tt_score - (se_margin() * depth as i32) / 16;
                let s_depth = (depth - 1) / 2;


                self.excluded[ply] = mv;
                let score = self.negamax::<false, false>(
                    board,
                    s_depth,
                    s_beta - 1,
                    s_beta,
                    ply,
                    false,
                    cut_node
                );
                self.excluded[ply] = Move::NULL;

                self.cont_stack[ply] = Some(ContKey { piece: board.piece_at(mv.from()), square: mv.to(), in_check });

                if score < s_beta {
                    extension = 1;
                    if !PV && score < s_beta - se_double_margin() {
                        extension = 2;
                    }
                } else if s_beta >= beta && !PV {
                    return s_beta;
                } else if tt_score > beta {
                    extension = -2;
                } else if cut_node {
                    extension = -se_cut_node_neg_ext();
                }

            }

            let moved = board.piece_at(mv.from());
            self.cont_stack[ply] = Some(ContKey { piece: moved, square: mv.to(), in_check });


            let hist = if i != 0 && mv.is_quiet() {
                self.thread_data.quiet_history(stm, moved, mv, &prev_keys)
            } else {
                0
            };

            if !PV && !in_check && best > -Score::MAX {


                if Self::should_see_prune(board, depth, mv) {
                    continue;
                }

                if mv.is_quiet() && (Self::should_lmp(depth, i) || Self::should_futility(depth, static_eval, alpha))
                {
                    move_picker.skip_quiets();
                    continue;
                }

                if mv.is_quiet() && Self::should_hist_prune(mv, depth, hist, killers, alpha) {
                    continue
                }
            }

            let delta = Delta::new(board, mv);

            board.make_move(mv);
            self.trans_table.prefetch(board.hash());

            let pre_search_nodes = self.nodes;

            push(&NETWORK, board, &mut self.accumulator_stack[ply + 1], &delta, &mut self.finny_table);

            let give_check = board.is_check();

            // temporarily scrap this check extension
            // if give_check && ply < self.root_depth / 2 {
            //     extension += 1;
            // }
            let new_depth = (depth as i32 - 1 + extension).max(0) as usize;

            let mut score;

            if i == 0 {
                score = -self.negamax::<false, PV>(
                    board,
                    new_depth,
                    -beta,
                    -alpha,
                    ply + 1,
                    true,
                    !PV && !cut_node
                );
            } else {
                let r = if !ROOT && self.should_lmr(i, depth, mv, give_check, in_check, killers) {
                    Self::lmr_reduction(depth, i, hist, cut_node)
                } else { 0 };
                let r = r.min(new_depth.saturating_sub(1) as i32).max(0);
                let reduced_depth = new_depth - r as usize;

                score = -self.negamax::<false, false>(
                    board,
                    reduced_depth,
                    -alpha - 1,
                    -alpha,
                    ply + 1,
                    true,
                    true
                );

                // re-search: the reduction was wrong
                if score > alpha && reduced_depth < new_depth {
                    score = -self.negamax::<false, false>(
                        board,
                        new_depth,
                        -alpha - 1,
                        -alpha,
                        ply + 1,
                        true,
                        !cut_node
                    );
                }

                // new PV
                if score > alpha && score < beta {
                    score = -self.negamax::<false, PV>(
                        board,
                        new_depth,
                        -beta,
                        -alpha,
                        ply + 1,
                        true,
                        false
                    );
                }
            }

            board.unmake_move(mv);
            i += 1;

            if ROOT {
                let count = self.nodes - pre_search_nodes;
                self.node_counter[mv.from()][mv.to()] += count;
                self.node_counter[0][0] += count;
            }

            if score > best {
                best = score;
                best_move = mv;

                if ROOT {
                    self.root_best_move = mv;
                }
            }

            if best > alpha {
                alpha = best;

                if PV {
                    self.pv_table.update(ply, best_move);
                }
            }

            if alpha >= beta {
                if mv.is_quiet() {
                    let quiet_bonus = (hist_quiet_bonus_mult() * depth as i32).min(hist_quiet_bonus_max()) - hist_quiet_bonus_off();
                    let quiet_malus = (hist_quiet_malus_mult() * depth as i32).min(hist_quiet_malus_max()) - hist_quiet_malus_off() - hist_quiet_malus_decay() * n_failed as i32;
                    let cont_bonus  = (hist_cont_bonus_mult() * depth as i32).min(hist_cont_bonus_max()) - hist_cont_bonus_off();
                    let cont_malus  = (hist_cont_malus_mult() * depth as i32).min(hist_cont_malus_max()) - hist_cont_malus_off() - hist_cont_malus_decay() * n_failed as i32;

                    self.thread_data.killer.store(mv, ply);
                    self.thread_data.butterfly.update(stm, mv.from(), mv.to(), quiet_bonus);
                    for i in 0..CONT_LEN {
                        if let Some(prev) = prev_keys[i] {
                            self.thread_data.continuation.update(prev.piece, prev.square, moved, mv.to(), cont_bonus);
                        }
                    }

                    for j in 0..n_failed {
                        let failed = failure[j];
                        let denom = 1024 + hist_malus_scale_decay() * j as i32;
                        let scale = 1024 * 1024 / (denom * denom / 1024);

                        self.thread_data.butterfly.update(stm, failed.from(), failed.to(), -quiet_malus * scale / 1024);
                        for i in 0..CONT_LEN {
                            if let Some(prev) = prev_keys[i] {
                                self.thread_data.continuation.update(prev.piece, prev.square, board.piece_at(failed.from()), failed.to(), -cont_malus * scale / 1024);
                            }
                        }
                    }
                } else {
                    let noisy_bonus = (hist_noisy_bonus_mult() * depth as i32).min(hist_noisy_bonus_max()) - hist_noisy_bonus_off();
                    self.thread_data.capture.update(moved, mv.capture_square(), board.piece_at(mv.capture_square()).piece_type(), noisy_bonus);
                }

                let noisy_malus = (hist_noisy_malus_mult() * depth as i32).min(hist_noisy_malus_max()) - hist_noisy_malus_off() - hist_noisy_malus_decay() * n_noisy_failed as i32;

                for j in 0..n_noisy_failed {
                    let failed = noisy_failure[j];
                    let captured = board.piece_at(failed.capture_square()).piece_type();
                    self.thread_data.capture.update(board.piece_at(failed.from()), failed.capture_square(), captured, -noisy_malus);
                }

                break;
            };

            if mv.is_quiet() {
                if n_failed != 32 {
                    failure[n_failed] = mv;
                    n_failed += 1;
                }
            } else if n_noisy_failed != 32 {
                noisy_failure[n_noisy_failed] = mv;
                n_noisy_failed += 1;
            }

        }


        if self.stopped {
            return 0;
        }

        let bound =
        if best <= alpha_orig { BoundType::Upper }
        else if best >= beta  { BoundType::Lower }
        else                  { BoundType::Exact };

        if excluded_move.is_null() {
            self.trans_table.store(board.hash(), Score::to_tt(best, ply), best_move, depth, bound, raw_eval, tt_pv);
        }

        if Self::should_correction(in_check, excluded_move, best_move, bound, best, static_eval) {
            let bonus = ((best - static_eval) * depth as i32 * corr_bonus_mult() / 100).clamp(-MAX_CORR / 4, MAX_CORR / 4);

            self.thread_data.pawn_corr.update(stm, board.pawn_key(), bonus);
            for c in [Color::White, Color::Black] {
                self.thread_data.non_pawn_corr[c].update(stm, board.non_pawn_key(c), bonus);
            }
            self.thread_data.minor_corr.update(stm, board.minor_key(), bonus);
            self.thread_data.major_corr.update(stm, board.major_key(), bonus);
            self.update_cont_corr(ply, bonus);
        }

        best
    }

    pub fn iterative(&mut self, board: &mut Board, max_depth: usize) -> (Move, i32) {
        self.node_counter = Box::from([[0; Square::NUM]; Square::NUM]);

        let mut best = {
            let mut picker = MovePicker::new(Move::NULL);
            picker.gen_move(board, false);
            (picker.random(board.hash()), 0)
        };

        let mut alpha = -Score::INF;
        let mut beta = Score::INF;
        let mut best_pv: Vec<Move> = Vec::new();
        let mut stable_tracker = StableTracker::new();

        self.refresh_accumulators(board, 0);

        for depth in 1..=max_depth {
            if self.time_control.clock.elapsed() > self.time_control.soft_lim || self.nodes >= self.time_control.soft_node {
                break;
            }
            self.root_depth = depth;
            let mut alpha_tries: usize = 0;
            let mut beta_tries: usize = 0;

            let mut score = self.negamax::<true, true>(
                board,
                depth,
                alpha,
                beta,
                0,
                true,
                false
            );

            while !self.stopped && (alpha >= score || beta <= score) {
                if alpha >= score {
                    alpha -= match alpha_tries {
                        0 => asp_window(),
                        1 => 120,
                        2 => 200,
                        _ => alpha + Score::INF
                    };
                    alpha_tries += 1;
                }
                if beta <= score {
                    beta += match beta_tries {
                        0 => asp_window(),
                        1 => 120,
                        2 => 200,
                        _ => Score::INF - beta
                    };
                    beta_tries += 1;
                }
                score = self.negamax::<true, true>(
                    board,
                    depth,
                    alpha,
                    beta,
                    0,
                    true,
                    false
                );
            }

            if self.stopped || self.root_best_move.is_null() {
                break;
            }

            let result = (self.root_best_move, score);
            stable_tracker.update(result.0, result.1, depth, &mut self.time_control, self.node_counter[result.0.from()][result.0.to()], self.node_counter[0][0]);

            alpha = result.1 - asp_window();
            beta = result.1 + asp_window();
            best = result;
            best_pv = Vec::from(self.pv_table.get_line(0));
            self.extend_pv_from_tt(board, &mut best_pv);
            self.ponder_move = best_pv.get(1).copied().unwrap_or(Move::NULL);

            if !self.silent {
                let score = if Score::is_mate(best.1) {
                    format!("mate {}", Score::mate_distance(best.1))
                } else {
                    format!("cp {}", best.1)
                };
                let ellapsed = self.time_control.start.elapsed();
                self.shared_nodes.store(self.thread_id, self.nodes);
                let nodes = self.shared_nodes.total();
                let nps = (nodes as f64 / ellapsed.as_secs_f64().max(f64::EPSILON)) as u64;
                println!(
                    "info depth {depth} score {} nodes {} nps {nps} hashfull {} time {} pv {}",
                    score,
                    nodes,
                    self.trans_table.hashfull(),
                    ellapsed.as_millis(),
                    best_pv.iter()
                           .map(|x| x.to_string())
                           .collect::<Vec<_>>()
                           .join(" ")
                );
            }

            if Score::is_mate(best.1) && best.1 > 0 {
                let plies_till_mate = (Score::MAX - best.1.abs()) as usize;
                if plies_till_mate <= depth {
                    break
                }

            }

        }
        best
    }
    
    fn extend_pv_from_tt(&self, board: &Board, pv: &mut Vec<Move>) {
        const PV_CAP: usize = 64;

        let mut board = board.clone();
        for &mv in pv.iter() {
            board.make_move(mv);
        }

        if board.is_draw(pv.len()) {
            return;
        }

        // A TT walk will happily hand back a cycle, so remember where we have been.
        let mut seen: Vec<u64> = Vec::with_capacity(PV_CAP);

        while pv.len() < PV_CAP {
            let key = board.hash();
            if seen.contains(&key) {
                break;
            }
            seen.push(key);

            let Some(hit) = self.trans_table.probe(key) else { break };
            let mv = hit.mv;

            if mv.is_null() || !Self::pv_move_is_legal(&board, mv) {
                break;
            }

            board.make_move(mv);
            pv.push(mv);

            if board.is_draw(pv.len()) {
                break;
            }
        }
    }

    fn pv_move_is_legal(board: &Board, mv: Move) -> bool {
        let mut list = MoveList::new();
        board.gen_move(&mut list, false);
        (0..list.len()).any(|i| list.get_nth(i) == mv)
    }

    // i is the move number in move ordering
    fn should_lmr(&self, i: usize, depth: usize, mv: Move, is_check: bool, escaping_check: bool, killers: (Move, Move)) -> bool {
        if i < lmr_min_moves() as usize { return false }
        if depth < lmr_min_depth() as usize { return false }
        if mv.is_capture() { return false }
        if mv.is_promotion() { return false }
        if killers.0 == mv || killers.1 == mv {
            return false
        }
        if is_check { return false }
        if escaping_check { return false }
        true
    }

    fn should_nmp(&self, beta: i32, depth: usize, board: &Board, static_eval: i32) -> bool {
        if depth < nmp_min_depth() as usize { return false }
        if board.is_check() { return false }
        if Score::is_mate(beta) { return false }
        if static_eval < beta { return false }
        if !has_non_pawn_piece(board, board.stm()) { return false }
        if Score::is_mate(beta) { return false }
        true
    }

    fn should_rfp(&self, board: &Board, beta: i32, depth: usize) -> bool {
        if board.is_check() { return false }
        if Score::is_mate(beta) { return false }
        if depth > rfp_max_depth() as usize { return false }
        true
    }

    fn should_lmp(depth: usize, i: usize) -> bool {
        (depth <= lmp_max_depth() as usize) && (i >= ((lmp_base() as usize + depth * depth) * 3 / 2))
    }

    fn should_futility(depth: usize, static_eval: i32, alpha: i32) -> bool {
        (depth <= fp_max_depth() as usize) && ((static_eval + fp_margin_mult() * depth as i32) <= alpha) && !Score::is_mate(alpha)
    }

    fn should_see_prune(board: &Board, depth: usize, mv: Move) -> bool {
        (depth < 5) && !see(board, mv, Self::see_threshold(depth, mv))
    }

    fn should_hist_prune(mv: Move, depth: usize, hist: i32, killers: (Move, Move), alpha: i32) -> bool {
        (depth < 5) && (hist < -hist_prune_margin() * (depth as i32)) && (killers.0 != mv && killers.1 != mv) && !Score::is_mate(alpha)
    }

    fn should_razor(pv: bool, in_check: bool, static_eval: i32, alpha: i32, depth: usize, tt_move: Move, tt_bound: BoundType) -> bool {
        !pv
        && !in_check
        // && alpha < 2000
        && static_eval < alpha - razor_margin() * (depth * depth) as i32
        // && !tt_move.is_quiet()
        // && tt_bound != BoundType::Lower
        && depth <= razor_max_depth() as usize
    }

    fn should_correction(in_check: bool, excluded_move: Move, best_move: Move, bound: BoundType, best: i32, static_eval: i32) -> bool {
        !in_check &&
            excluded_move.is_null() &&
            (best_move.is_null() || !best_move.is_noisy()) &&
            match bound {
                BoundType::Exact => { true }
                BoundType::Lower => { best >= static_eval }
                BoundType::Upper => { best <= static_eval }
            }
    }

    fn should_iir(root: bool, depth: usize, tt_move: Move) -> bool {
        !root && (depth >= iir_min_depth() as usize) && tt_move.is_null()
    }

    fn should_probcut(
        pv: bool, 
        in_check: bool, 
        depth: usize, 
        excluded_move: Move, 
        beta: i32, 
        is_tt_hit: bool,
        tt_depth: usize, 
        tt_score: i32, 
        pc_beta: i32
    ) -> bool { 
        !pv && 
        !in_check && 
        depth >= probcut_min_depth() as usize && 
        excluded_move.is_null() && 
        !Score::is_mate(beta) && 
        !(is_tt_hit && tt_depth + 3 >= depth && tt_score < pc_beta)
    }


    fn lmr_reduction(depth: usize, i: usize, hist: i32, cut_node: bool) -> i32 {
        let mut r = lmr_base();
        r += ((LN[depth.min(255)] * LN[i]) >> 10) * lmr_mult() >> 10;
        r -= hist * lmr_hist_mult() >> 10;
        r += cut_node as i32 * lmr_cut_node();
        r >> 10
    }

    fn nmp_reduction(depth: usize) -> usize {
        nmp_base() as usize + depth / nmp_depth_div() as usize
    }

    fn rfp_margin(depth: usize, improving: bool) -> i32 {
        rfp_margin_mult() * depth as i32 - (improving as i32) * rfp_margin_mult() * rfp_improvement_mult() / 100
    }

    fn see_threshold(depth: usize, mv: Move) -> i32 {
        (depth as i32) * if mv.is_quiet() { see_quiet_margin() } else { see_noisy_margin() }
    }

    fn iir_reduction(depth: usize) -> usize {
        if depth > 15 { 2 } else { 1 }
    }

    fn cont_keys(&self, ply: usize) -> [Option<ContKey>; CONT_LEN] {
        std::array::from_fn(|i| {
            let off = CONT_OFFSET[i];
            if ply >= off { self.cont_stack[ply - off] } else { None }
        })
    }

    fn refresh_accumulators(&mut self, board: &Board, ply: usize) {
        for color in Color::ALL {
            let (mirror, bucket) = king_context(board, color);

            self.accumulator_stack[ply].accs[color] = self.finny_table.refresh(&NETWORK, board, color, mirror, bucket);
            self.accumulator_stack[ply].mirror[color] = mirror;
            self.accumulator_stack[ply].bucket[color] = bucket;
        }
        self.accumulator_stack[ply].computed = [true; 2];

    }

    fn corrected_eval(&self, board: &Board, raw_eval: i32, ply: usize) -> i32 {
        let stm = board.stm();

        let pawn_entry = self.thread_data.pawn_corr.probe(stm, board.pawn_key());
        let non_pawn_entry = self.thread_data.non_pawn_corr[Color::White].probe(stm, board.non_pawn_key(Color::White))
                           + self.thread_data.non_pawn_corr[Color::Black].probe(stm, board.non_pawn_key(Color::Black));
        let minor_entry = self.thread_data.minor_corr.probe(stm, board.minor_key());
        let [cont_2, cont_4, cont_6] = self.cont_corr_entries(ply);
        let correction = (
            pawn_entry * corr_w_pawn() +
            non_pawn_entry * corr_w_non_pawn() +
            minor_entry * corr_w_minor() +
            (cont_2 + cont_4) * corr_w_cont() +
            cont_6 * corr_w_cont_far()
        ) / (corr_div() * 128);
        (raw_eval + correction).clamp(-Score::MATE, Score::MATE)
    }

    fn cont_corr_entries(&self, ply: usize) -> [i32; 3] {
        let keys = self.cont_keys(ply);
        let Some(last) = keys[0] else { return [0; 3] };
        CONT_CORR_PAIRS.map(|(slot, _)| match keys[slot] {
            Some(prev) => self.thread_data.cont_corr.probe(prev.in_check, prev.piece, last.piece, prev.square, last.square),
            None => 0,
        })
    }

    fn update_cont_corr(&mut self, ply: usize, bonus: i32) {
        let keys = self.cont_keys(ply);
        let Some(last) = keys[0] else { return };
        for (slot, scale) in CONT_CORR_PAIRS {
            if let Some(prev) = keys[slot] {
                self.thread_data.cont_corr.update(prev.in_check, prev.piece, last.piece, prev.square, last.square, bonus * scale / 128);
            }
        }
    }
}

fn has_non_pawn_piece(board: &Board, color: Color) -> bool {
    let bb =
            board.piece_type_bb(PieceType::Queen) |
            board.piece_type_bb(PieceType::Bishop) |
            board.piece_type_bb(PieceType::Knight) |
            board.piece_type_bb(PieceType::Rook);

    !(bb & board.color_bb(color)).is_empty()

}
