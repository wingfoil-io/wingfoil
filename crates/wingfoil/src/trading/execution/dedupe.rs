//! Opt-in deduplication of fills, before anything reads them.
//!
//! The venue contract is that each execution is sent once
//! ([`venue`](crate::trading::execution::venue)): the position fold books
//! every fill it is handed, so a repeat is a double count. That contract is
//! the venue's to keep, and most do. The caller who knows theirs may not —
//! a session that replays executions on reconnect, a feed handler that
//! re-sends after a gap — puts a [`FillDedupe`] on the fills before any
//! reader folds them, and pays for the memory it names. Nobody else pays
//! anything: without the filter, nothing in this layer reads
//! [`ExecId`] at all.
//!
//! # Filter the reports, not only the fills
//!
//! The place to put it is on the reports, before the session hands them
//! out: [`filter_reports`](FillDedupe::filter_reports) withholds a
//! repeated fill and passes every other report — ack, reject, cancel,
//! expiry, trigger — through untouched, so the OMS and the algos, which
//! read `session.reports`, and the book and reconciler downstream of it
//! all see the same executions, once. Filtering only the fills a caller
//! folds (what `session.fills()` hands out) is a partial fix: the book
//! is protected and the OMS is not, and a replayed fill still lands on
//! the slot it names. [`filter`](FillDedupe::filter) and
//! [`admit`](FillDedupe::admit) remain for a caller who genuinely holds
//! fills alone and no reports.
//!
//! # What counts as the same execution
//!
//! The key is `(instrument, exec_id)`. The instrument is in the key because
//! an exec id is only unique where the venue minted it, and a venue that
//! numbers executions per contract hands the same id to two instruments
//! without either being a repeat. Partial fills of one order carry
//! different exec ids, so they all pass: this filters repeats of an
//! execution, never executions of an order.
//!
//! A fill with an empty [`exec_id`](Fill::exec_id) always passes and is
//! never remembered. The empty id is the [`Default`] placeholder, not an
//! id a venue sent, so there is nothing to match a repeat on — two such
//! fills are two executions the venue did not name, and dropping the
//! second would be inventing a fact about it.
//!
//! # Bounded, oldest forgotten first
//!
//! The memory is bounded by a count the caller names, and the oldest
//! remembered execution is forgotten first. A repeat that arrives after
//! its original has been forgotten passes, and is remembered afresh: the
//! bound is a statement about how far back a replay can reach, which is
//! the caller's to make, because only the caller knows how their venue
//! replays. A dropped repeat does not refresh its original's place in
//! that order — the original is still the oldest thing remembered, and a
//! venue replaying one execution forever must not pin it while newer
//! executions are forgotten around it.
//!
//! # A repeat that disagrees is counted apart
//!
//! A repeat whose `side`, `qty` or `price` differs from the execution
//! first seen under its key is dropped like any other repeat — the first
//! sighting is the one every reader already folded, and letting the
//! second through would book a different trade under the same name. But
//! it is not the same fact as a plain replay: somewhere, two versions of
//! one execution exist. So it is counted separately, in
//! [`conflicts`](FillDedupe::conflicts), where a caller can alarm on it,
//! rather than folded into [`dropped`](FillDedupe::dropped) where it
//! would read as ordinary replay noise. The stored sighting is not
//! updated by a conflict: a third arrival matching the first is still a
//! plain repeat, and one matching the conflict is still a conflict.
//!
//! ```
//! use wingfoil::trading::execution::dedupe::FillDedupe;
//! use wingfoil::trading::execution::exec_id::ExecId;
//! use wingfoil::trading::execution::order::Fill;
//!
//! let fill = Fill {
//!     exec_id: ExecId::new("48079254").unwrap(),
//!     instrument: 7u32,
//!     ..Default::default()
//! };
//! let mut dedupe = FillDedupe::new(1024);
//! assert_eq!(dedupe.filter(&[fill]).len(), 1);
//! // The same execution again — a replayed burst, say — comes out no
//! // second time, and the drop is counted.
//! assert!(dedupe.filter(&[fill]).is_empty());
//! assert_eq!(dedupe.dropped(), 1);
//! ```

use std::collections::{HashMap, VecDeque};

use crate::Burst;
use crate::trading::execution::edge::Report;
use crate::trading::execution::exec_id::ExecId;
use crate::trading::execution::order::{Fill, Instrument};
use crate::trading::market::{Px, Qty, Side};

/// What the first sighting of an execution said, for telling a plain
/// repeat from a conflicting one: the fields that make it the trade it
/// is. The rest of the fill — fee, filled, remaining, times — may
/// legitimately be restated by a venue between sightings without the
/// execution becoming a different trade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sighted {
    side: Side,
    qty: Qty,
    price: Px,
}

/// A bounded memory of executions already seen, filtering repeats out of
/// a burst of fills before any reader folds them. See the
/// [module docs](self) for what counts as a repeat and why the bound is
/// the caller's.
///
/// Pure, like [`Book`](crate::trading::execution::position::Book): no
/// graph, no clock, no I/O. The caller holds it where the reports
/// arrive and hands each burst through
/// [`filter_reports`](Self::filter_reports) before the session hands
/// them out, so every reader of the reports sees the same executions
/// once. [`filter`](Self::filter) and [`admit`](Self::admit) are the
/// same judgement for a caller who holds fills alone.
///
/// No `Default`: a filter that remembered nothing would pass every repeat
/// while looking wired in, so the capacity is always named.
#[derive(Clone, Debug)]
pub struct FillDedupe<I> {
    /// How many executions are remembered at most.
    capacity: usize,
    /// The first sighting of each remembered execution, by key.
    seen: HashMap<(I, ExecId), Sighted>,
    /// The remembered keys in arrival order, oldest at the front: the
    /// order they are forgotten in. One entry per key in `seen`.
    order: VecDeque<(I, ExecId)>,
    /// Plain repeats withheld.
    dropped: u64,
    /// Repeats withheld whose side, quantity or price disagreed with the
    /// first sighting. Counted apart from `dropped`, never in it.
    conflicts: u64,
}

impl<I: Instrument> FillDedupe<I> {
    /// A filter remembering at most `capacity` executions, forgetting the
    /// oldest first.
    ///
    /// A capacity of zero remembers nothing and passes everything: the
    /// bound held to its letter, for a caller who wants the filter wired
    /// in but switched off. It is not a sensible resting state — it
    /// reads as protection and is none — so name a real bound, sized to
    /// how far back a replay can reach.
    pub fn new(capacity: usize) -> FillDedupe<I> {
        FillDedupe {
            capacity,
            seen: HashMap::new(),
            order: VecDeque::new(),
            dropped: 0,
            conflicts: 0,
        }
    }

    /// The reports of one burst with repeated fills withheld, in burst
    /// order: every non-fill report passes through untouched.
    ///
    /// This is the entry point to wire in. Call it on each burst of
    /// reports, in arrival order, before the session hands them out —
    /// the OMS and the algos read `session.reports`, not the fills
    /// alone, so filtering there is what keeps a replayed execution
    /// from every reader at once: OMS, algo, book and reconciler alike.
    /// Filtering only the fills leaves the OMS reading the replay.
    pub fn filter_reports(&mut self, reports: &[Report<I>]) -> Burst<Report<I>> {
        reports
            .iter()
            .filter(|report| match report {
                Report::Fill(fill) => self.admit(fill),
                _ => true,
            })
            .copied()
            .collect()
    }

    /// The fills of one burst that are not repeats, in burst order.
    ///
    /// For a caller who holds fills alone. A caller holding the reports
    /// wants [`filter_reports`](Self::filter_reports): this, applied to
    /// `session.fills()`, protects the fold and leaves the OMS and the
    /// algos reading the replay off `session.reports`.
    ///
    /// Call it on every burst, in arrival order, before any reader sees
    /// the fills: a repeat inside the burst it first arrived in is
    /// dropped exactly as one arriving bursts later is.
    pub fn filter(&mut self, fills: &[Fill<I>]) -> Burst<Fill<I>> {
        fills
            .iter()
            .filter(|fill| self.admit(fill))
            .copied()
            .collect()
    }

    /// Whether `fill` is a first sighting and may be read, remembering it
    /// if it is. A repeat — plain or conflicting — answers `false` and is
    /// counted; a fill with an empty exec id always answers `true` and
    /// is never remembered.
    pub fn admit(&mut self, fill: &Fill<I>) -> bool {
        if fill.exec_id.is_empty() || self.capacity == 0 {
            return true;
        }
        let key = (fill.instrument, fill.exec_id);
        if let Some(sighted) = self.seen.get(&key) {
            if sighted.side == fill.side && sighted.qty == fill.qty && sighted.price == fill.price {
                self.dropped = self.dropped.saturating_add(1);
            } else {
                self.conflicts = self.conflicts.saturating_add(1);
            }
            return false;
        }
        while self.order.len() >= self.capacity {
            // `order` and `seen` hold the same keys, so the front is
            // there to forget; the `if let` is the bound's proof, not a
            // case that arises.
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            } else {
                break;
            }
        }
        self.seen.insert(
            key,
            Sighted {
                side: fill.side,
                qty: fill.qty,
                price: fill.price,
            },
        );
        self.order.push_back(key);
        true
    }

    /// How many executions are remembered at most: the bound named at
    /// [`new`](Self::new).
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// How many executions are remembered now. Never above
    /// [`capacity`](Self::capacity).
    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// Whether nothing is remembered yet.
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Plain repeats withheld so far: the same execution, saying the
    /// same thing, arriving again. Conflicting repeats are not in this
    /// count; they are [`conflicts`](Self::conflicts). The two together
    /// are everything withheld.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Repeats withheld so far whose `side`, `qty` or `price` disagreed
    /// with the first sighting of their execution — two versions of one
    /// trade, which is a fact worth alarming on rather than replay noise.
    pub fn conflicts(&self) -> u64 {
        self.conflicts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trading::execution::edge::{Ack, Reject, Retired};
    use crate::trading::execution::order::{ClientOrderId, Liquidity};

    /// A venue listing tickers by number.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
    struct Ticker(u8);

    const A: Ticker = Ticker(1);
    const B: Ticker = Ticker(2);

    fn q(text: &str) -> Qty {
        Qty::parse(text).unwrap()
    }

    /// A fill of `qty` at `price` on `ticker`, named `exec_id` — or
    /// unnamed, where `exec_id` is empty, as a simulator's fills are.
    fn fill(ticker: Ticker, exec_id: &str, side: Side, qty: &str, price: &str) -> Fill<Ticker> {
        Fill {
            order: ClientOrderId(1),
            exec_id: if exec_id.is_empty() {
                ExecId::default()
            } else {
                ExecId::new(exec_id).unwrap()
            },
            instrument: ticker,
            side,
            qty: q(qty),
            filled: q(qty),
            remaining: Qty::ZERO,
            price: Px::parse(price).unwrap(),
            fee: Qty::ZERO,
            liquidity: Liquidity::Maker,
            ..Default::default()
        }
    }

    fn buy(ticker: Ticker, exec_id: &str) -> Fill<Ticker> {
        fill(ticker, exec_id, Side::Bid, "2", "100")
    }

    /// The same execution twice in one burst comes out once: a venue
    /// repeating itself inside an instant is no different from one
    /// repeating itself across instants, and the fold downstream must
    /// book it once either way.
    #[test]
    fn the_same_execution_twice_in_one_burst_comes_out_once() {
        let mut dedupe = FillDedupe::new(16);
        let out = dedupe.filter(&[buy(A, "e1"), buy(A, "e1")]);
        assert_eq!(out.as_slice(), &[buy(A, "e1")]);
        assert_eq!(dedupe.dropped(), 1);
        assert_eq!(dedupe.conflicts(), 0);
    }

    /// The same execution in two bursts — the reconnect replay this
    /// exists for — comes out of the first and not the second, and a
    /// third arrival is dropped and counted the same way.
    #[test]
    fn the_same_execution_in_two_bursts_comes_out_once() {
        let mut dedupe = FillDedupe::new(16);
        assert_eq!(dedupe.filter(&[buy(A, "e1")]).len(), 1);
        assert!(dedupe.filter(&[buy(A, "e1")]).is_empty());
        assert!(dedupe.filter(&[buy(A, "e1")]).is_empty());
        assert_eq!(dedupe.dropped(), 2);
    }

    /// Partial fills of one order are different executions with
    /// different ids, however alike they look: every one passes, in
    /// order, and none is counted.
    #[test]
    fn partial_fills_with_different_ids_all_pass() {
        let mut dedupe = FillDedupe::new(16);
        let partials = [
            fill(A, "e1", Side::Bid, "1", "100"),
            fill(A, "e2", Side::Bid, "1", "100"),
            fill(A, "e3", Side::Bid, "1", "101"),
        ];
        assert_eq!(dedupe.filter(&partials).as_slice(), &partials);
        assert_eq!(dedupe.dropped(), 0);
        assert_eq!(dedupe.len(), 3);
    }

    /// An exec id is only unique where it was minted: the same id on two
    /// instruments is two executions, both pass, and a repeat of either
    /// is then dropped against its own instrument.
    #[test]
    fn the_same_id_on_two_instruments_comes_out_twice() {
        let mut dedupe = FillDedupe::new(16);
        let out = dedupe.filter(&[buy(A, "e1"), buy(B, "e1")]);
        assert_eq!(out.as_slice(), &[buy(A, "e1"), buy(B, "e1")]);
        assert!(dedupe.filter(&[buy(A, "e1"), buy(B, "e1")]).is_empty());
        assert_eq!(dedupe.dropped(), 2);
    }

    /// A fill the venue did not name cannot be matched against anything:
    /// it always passes, is never remembered, and a named fill beside it
    /// is remembered as usual.
    #[test]
    fn a_fill_without_an_id_always_passes_and_is_never_remembered() {
        let mut dedupe = FillDedupe::new(16);
        let unnamed = buy(A, "");
        assert_eq!(
            dedupe.filter(&[unnamed, unnamed, buy(A, "e1")]).len(),
            3,
            "both unnamed fills pass"
        );
        assert_eq!(dedupe.filter(&[unnamed]).len(), 1);
        assert_eq!(dedupe.len(), 1, "only the named execution is remembered");
        assert_eq!(dedupe.dropped(), 0);
        assert_eq!(dedupe.conflicts(), 0);
    }

    /// The bound holds and the oldest is forgotten first: past capacity,
    /// a repeat of the oldest passes again — it is beyond the reach the
    /// caller said a replay has — while a repeat of a newer execution
    /// is still dropped.
    #[test]
    fn the_bound_holds_and_the_oldest_is_forgotten_first() {
        let mut dedupe = FillDedupe::new(2);
        dedupe.filter(&[buy(A, "e1"), buy(A, "e2"), buy(A, "e3")]);
        assert_eq!(dedupe.len(), 2, "never above the named bound");
        assert_eq!(dedupe.capacity(), 2);
        // e2 and e3 are remembered; e1 was forgotten when e3 arrived.
        assert!(dedupe.filter(&[buy(A, "e3")]).is_empty());
        assert_eq!(dedupe.filter(&[buy(A, "e1")]).len(), 1);
        // Remembering e1 afresh forgets e2, now the oldest.
        assert_eq!(dedupe.filter(&[buy(A, "e2")]).len(), 1);
        assert_eq!(dedupe.len(), 2);
        assert_eq!(dedupe.dropped(), 1);
    }

    /// A dropped repeat does not refresh its original: the original is
    /// still the oldest remembered, and the next new execution forgets
    /// it — a venue replaying one execution must not pin it in memory
    /// while newer executions are forgotten around it.
    #[test]
    fn a_dropped_repeat_does_not_refresh_the_original() {
        let mut dedupe = FillDedupe::new(2);
        dedupe.filter(&[buy(A, "e1"), buy(A, "e2")]);
        assert!(dedupe.filter(&[buy(A, "e1")]).is_empty(), "the repeat");
        dedupe.filter(&[buy(A, "e3")]);
        assert_eq!(
            dedupe.filter(&[buy(A, "e1")]).len(),
            1,
            "e1 was forgotten despite its recent repeat"
        );
    }

    /// A repeat that disagrees — another side, quantity or price under
    /// the same key — is dropped like a plain repeat but counted apart,
    /// and it does not replace the first sighting: the original arriving
    /// again is still a plain repeat, the disagreement still a conflict.
    #[test]
    fn a_repeat_that_disagrees_is_dropped_and_counted_apart() {
        let mut dedupe = FillDedupe::new(16);
        assert_eq!(dedupe.filter(&[buy(A, "e1")]).len(), 1);
        for conflicting in [
            fill(A, "e1", Side::Ask, "2", "100"), // another side
            fill(A, "e1", Side::Bid, "3", "100"), // another quantity
            fill(A, "e1", Side::Bid, "2", "101"), // another price
        ] {
            assert!(dedupe.filter(&[conflicting]).is_empty());
        }
        assert_eq!(dedupe.conflicts(), 3);
        assert_eq!(dedupe.dropped(), 0, "conflicts are not plain drops");

        assert!(dedupe.filter(&[buy(A, "e1")]).is_empty());
        assert_eq!(dedupe.dropped(), 1, "the first sighting still stands");
        assert_eq!(dedupe.conflicts(), 3);
    }

    /// A capacity of zero is the filter switched off: everything passes,
    /// nothing is remembered or counted — the bound held to its letter.
    #[test]
    fn a_capacity_of_zero_remembers_nothing() {
        let mut dedupe = FillDedupe::new(0);
        assert_eq!(dedupe.filter(&[buy(A, "e1"), buy(A, "e1")]).len(), 2);
        assert!(dedupe.is_empty());
        assert_eq!(dedupe.dropped(), 0);
    }

    /// One fill at a time, for a caller whose fills do not arrive in
    /// bursts: the same judgement `filter` makes, fill by fill.
    #[test]
    fn admit_judges_one_fill_at_a_time() {
        let mut dedupe = FillDedupe::new(16);
        assert!(dedupe.admit(&buy(A, "e1")));
        assert!(!dedupe.admit(&buy(A, "e1")));
        assert!(dedupe.admit(&buy(A, "")));
        assert_eq!(dedupe.dropped(), 1);
        assert_eq!(dedupe.len(), 1);
    }

    /// On the reports, a repeated fill is withheld and everything else
    /// passes untouched, in order — ack, reject, cancel, expiry and
    /// trigger alike, however often they repeat. This is the wiring
    /// that protects the OMS and the algos, which read the reports and
    /// not the fills alone.
    #[test]
    fn filter_reports_withholds_only_the_repeated_fill() {
        let ack = Report::Ack(Ack {
            order: ClientOrderId(1),
            ..Ack::default()
        });
        let reject = Report::Reject(Reject::default());
        let cancelled = Report::Cancelled(Retired::default());
        let expired = Report::Expired(Retired::default());
        let triggered = Report::Triggered(Default::default());
        let fill = Report::Fill(buy(A, "e1"));
        let mut dedupe = FillDedupe::new(16);
        let burst = [ack, fill, reject, cancelled, expired, triggered];
        assert_eq!(dedupe.filter_reports(&burst).as_slice(), &burst);
        // The replay: the fill is gone, the rest come through again
        // exactly as sent — they are not executions and are never
        // remembered.
        assert_eq!(
            dedupe.filter_reports(&burst).as_slice(),
            &[ack, reject, cancelled, expired, triggered]
        );
        assert_eq!(dedupe.dropped(), 1);
        assert_eq!(dedupe.conflicts(), 0);
        assert_eq!(dedupe.len(), 1, "only the execution is remembered");
    }
}
