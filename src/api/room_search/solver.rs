//! Incremental Cartesian search with the same joint sample set for every room.
mod samples;
use super::{reward::EventRoom, Formation, SearchCandidate};
use crate::{
    gekiso::{room, Chart},
    master::Master,
};
use num_bigint::BigUint;
use num_traits::ToPrimitive;
use samples::SampleScores;
pub(crate) use samples::{Draw, Objective};
use serde_json::{json, Value};
use std::collections::BTreeSet;

enum Phase {
    Inventory,
    Bounds,
    Search,
    Complete,
}

struct Winner {
    indices: Vec<usize>,
    scores: SampleScores,
}

#[derive(Clone, Copy)]
pub(crate) struct GradeGate {
    pub room_threshold: i64,
    pub required_hits: usize,
    pub validation: bool,
}

struct Bounds {
    // Only complete sets of histories enter these tables. A partial maximum is a lower bound.
    scores: Vec<Vec<i32>>,
    seat_max: Vec<i32>,
    seat: usize,
    history: usize,
    partial_max: i32,
}

pub(crate) struct Search {
    charts: Vec<Chart>,
    samples: Vec<Vec<Draw>>,
    objective: Objective,
    ss: Option<i64>,
    grades: Option<Vec<(usize, i64)>>,
    gate: Option<GradeGate>,
    excluded_formation: Option<Vec<Formation>>,
    reward_maxima: Vec<i128>,
    // The probe or Cartesian cursor stays in place until every sample is included.
    partial: Option<SampleScores>,
    candidates: Vec<Vec<SearchCandidate>>,
    best: Option<Winner>,
    phase: Phase,
    pending_probe: Option<Vec<usize>>,
    reward_probe: Option<Vec<usize>>,
    unplayed_seeds: Vec<(usize, usize)>,
    probes: BTreeSet<Vec<usize>>,
    bounds: Option<Bounds>,
    cursor: Vec<usize>,
    strides: Vec<BigUint>,
    total: Option<BigUint>,
    evaluated: BigUint,
    pruned: BigUint,
    bound_replays: BigUint,
}

// Keep exact counts in JavaScript, including candidate products beyond Number.MAX_SAFE_INTEGER.
fn count(n: &BigUint) -> Value {
    match n.to_u64() {
        Some(small) if small < (1 << 53) => json!(small),
        _ => json!(n.to_string()),
    }
}

impl Search {
    pub(crate) fn new(
        charts: Vec<Chart>,
        samples: Vec<Vec<Draw>>,
        objective: Objective,
        ss: Option<i64>,
        grades: Option<Vec<(usize, i64)>>,
        gate: Option<GradeGate>,
        excluded_formation: Option<Vec<Formation>>,
    ) -> Result<Self, String> {
        let n = samples.first().ok_or("empty room sample set")?.len();
        if !(2..=5).contains(&n) || samples.iter().any(|sample| sample.len() != n) {
            return Err("room samples must describe the same two to five seats".into());
        }
        for draw in samples.iter().flatten() {
            if draw.chart >= charts.len() || draw.order >= crate::live::orders().len() {
                return Err("room sample chart or skill order out of range".into());
            }
        }
        if objective == Objective::SsRate && ss.is_none() {
            return Err("SS rate requires a room SS threshold".into());
        }
        Ok(Self {
            charts,
            samples,
            objective,
            ss,
            grades,
            gate,
            excluded_formation,
            reward_maxima: vec![i128::MIN; n],
            partial: None,
            candidates: (0..n).map(|_| Vec::new()).collect(),
            best: None,
            phase: Phase::Inventory,
            pending_probe: None,
            reward_probe: None,
            unplayed_seeds: Vec::new(),
            probes: BTreeSet::new(),
            bounds: None,
            cursor: vec![0; n],
            strides: Vec::new(),
            total: None,
            evaluated: BigUint::default(),
            pruned: BigUint::default(),
            bound_replays: BigUint::default(),
        })
    }

    pub(crate) fn push_candidate(&mut self, seat: usize, candidate: SearchCandidate) {
        debug_assert!(matches!(self.phase, Phase::Inventory));
        if let Some(axis) = self.objective.reward_axis() {
            self.reward_maxima[seat] = self.reward_maxima[seat].max(
                candidate.rewards.as_ref().unwrap().max(axis)
            );
        }
        self.candidates[seat].push(candidate);
        let size = self.candidates[seat].len();
        if let Some(anchor) = self.probe_anchor() {
            // Geometric sampling improves the incumbent during collection with O(log size) probes.
            if self.reward_probe.is_none() && size.is_power_of_two() {
                let mut indices = anchor.to_vec();
                indices[seat] = size - 1;
                self.pending_probe = Some(indices);
            }
        } else if self.candidates.iter().all(|teams| !teams.is_empty()) {
            self.pending_probe = Some(vec![0; self.candidates.len()]);
        }
    }

    fn probe_anchor(&self) -> Option<&Vec<usize>> {
        // A room below the gate can anchor a probe, but cannot prune any formation.
        self.best.as_ref().map(|best| &best.indices).or_else(|| self.probes.first())
    }

    /// All seats keep their original first room. The next joint probe waits for
    /// the proposed event teams; locked and supporting seats keep index zero.
    pub(crate) fn plan_reward_probe(&mut self, seat: usize, index: Option<usize>) {
        if let Some(index) = index.filter(|&i| i != 0) {
            let indices = self
                .reward_probe
                .get_or_insert_with(|| vec![0; self.candidates.len()]);
            indices[seat] = index;
        }
    }

    pub(crate) fn has_probe(&self) -> bool {
        if self.pending_probe.is_some() {
            return true;
        }
        match &self.reward_probe {
            Some(indices) => !self.probes.is_empty()
                && self.candidates.iter().zip(indices).all(|(teams, &i)| i < teams.len()),
            None => !self.unplayed_seeds.is_empty() && self.probe_anchor().is_some(),
        }
    }

    pub(crate) fn push_seed(&mut self, seat: usize, candidate: SearchCandidate) {
        let index = self.candidates[seat].len();
        self.push_candidate(seat, candidate);
        self.unplayed_seeds.push((seat, index));
    }

    pub(crate) fn finish_inventory(&mut self) -> Result<(), String> {
        if !matches!(self.phase, Phase::Inventory) {
            return Ok(());
        }
        if let Some(s) = self.candidates.iter().position(Vec::is_empty) {
            return Err(format!("seat {} has no legal formation", s + 1));
        }
        let n = self.candidates.len();
        let mut product = BigUint::from(1u8);
        for teams in self.candidates.iter().rev() {
            self.strides.push(product.clone());
            product *= teams.len();
        }
        self.strides.reverse();
        // Compare the work for all bounds with replaying every remaining room (n seats per room).
        let teams: u128 = self.candidates.iter().map(|v| v.len() as u128).sum();
        let bound_cost = BigUint::from(teams * (n as u128).pow(3));
        let remaining = &product - &self.evaluated;
        self.phase = if self.evaluated == product {
            Phase::Complete
        } else if self.grades.is_none() && self.samples.len() == 1 && bound_cost < remaining * n {
            self.bounds = Some(Bounds {
                scores: vec![Vec::new(); n],
                seat_max: vec![i32::MIN; n],
                seat: 0,
                history: 0,
                partial_max: i32::MIN,
            });
            Phase::Bounds
        } else {
            Phase::Search
        };
        self.total = Some(product);
        Ok(())
    }

    pub(crate) fn complete(&self) -> bool {
        matches!(self.phase, Phase::Complete)
    }

    /// Returns true after scoring all samples of this formation. A cancelled
    /// replay leaves the previously accumulated samples and both cursors intact.
    fn evaluate_sample(&mut self, master: &Master, indices: &[usize]) -> Result<bool, String> {
        let sample_index = self.partial.as_ref().map_or(0, |scores| scores.count);
        let draws = &self.samples[sample_index];
        let charts: Vec<_> = draws.iter().map(|draw| &self.charts[draw.chart]).collect();
        let seats: Vec<_> = draws
            .iter()
            .enumerate()
            .map(|(s, draw)| self.candidates[s][indices[s]].seat(master, draw.order, draw.seed))
            .collect();
        let replay = room::replay_mixed(master, &charts, &seats)?;
        let hit = self.ss.is_some_and(|line| replay.total >= line);
        let grade_hit = self.gate.is_some_and(|gate| replay.total >= gate.room_threshold);
        let rewards = self.grades.as_ref().map_or_else(Vec::new, |lines| {
            let rank = EventRoom::rank(lines, replay.total);
            indices.iter().enumerate().map(|(s, &i)| {
                self.candidates[s][i].rewards.as_ref().unwrap().units(rank)
            }).collect()
        });
        if let Some(scores) = &mut self.partial {
            scores.add(&replay, hit, grade_hit, rewards);
        } else {
            self.partial = Some(SampleScores::first(replay, hit, grade_hit, rewards));
        }
        if sample_index + 1 < self.samples.len() {
            return Ok(false);
        }
        let scores = self.partial.take().unwrap();
        self.evaluated += 1u8;
        if self.gate.is_some_and(|gate| !gate.validation && scores.grade_hits < gate.required_hits) {
            return Ok(true);
        }
        if self.excluded_formation.as_ref().is_some_and(|teams| {
            indices.iter().enumerate().all(|(s, &i)| self.candidates[s][i].formation == teams[s])
        }) {
            return Ok(true);
        }
        if self.best.as_ref().is_none_or(|best| {
            let order = scores.cmp(&best.scores, self.objective);
            order.is_gt() || (order.is_eq() && self.candidates.iter()
                .zip(indices.iter().zip(&best.indices))
                .map(|(seat, (&a, &b))| seat[a].tie_order().cmp(&seat[b].tie_order()))
                .find(|order| !order.is_eq())
                .is_some_and(|order| order.is_lt()))
        }) {
            self.best = Some(Winner {
                indices: indices.to_vec(),
                scores,
            });
        }
        Ok(true)
    }

    fn next_bound(&mut self, master: &Master) -> Result<(), String> {
        let bounds = self.bounds.as_mut().unwrap();
        let n = self.candidates.len();
        let s = bounds.seat;
        let k = bounds.history;
        let ranks = [k / (n * n), (k / n) % n, k % n].map(|r| (r + 1) as i32);
        let candidate = &self.candidates[s][bounds.scores[s].len()];
        let draw = &self.samples[0][s];
        let score = room::score_for_ranks(
            master,
            &self.charts[draw.chart],
            candidate.seat(master, draw.order, draw.seed),
            ranks,
        )?;
        self.bound_replays += 1u8;
        bounds.partial_max = bounds.partial_max.max(score);
        bounds.history += 1;
        if bounds.history == n.pow(3) {
            bounds.scores[s].push(bounds.partial_max);
            bounds.seat_max[s] = bounds.seat_max[s].max(bounds.partial_max);
            bounds.history = 0;
            bounds.partial_max = i32::MIN;
            if bounds.scores[s].len() == self.candidates[s].len() {
                bounds.seat += 1;
            }
            if bounds.seat == n {
                self.phase = Phase::Search;
            }
        }
        Ok(())
    }

    // The suffixes of a prefix occupy consecutive positions in mixed-radix order.
    fn successor(&self, prefix_len: usize) -> Option<Vec<usize>> {
        let mut next = self.cursor.clone();
        for s in (0..prefix_len).rev() {
            if next[s] + 1 < self.candidates[s].len() {
                next[s] += 1;
                next[s + 1..].fill(0);
                return Some(next);
            }
        }
        None
    }

    fn prunable_prefix(&self, bounds: &Bounds, best: &Winner) -> Option<usize> {
        let mut upper: i64 = bounds.seat_max.iter().map(|&v| i64::from(v)).sum();
        let loses = |prefix_len, room_upper| {
            if let Objective::SeatMeanScore(seat) = self.objective {
                let seat_upper = if seat < prefix_len {
                    bounds.scores[seat][self.cursor[seat]]
                } else {
                    bounds.seat_max[seat]
                };
                let best_score = best.scores.first.scores[seat];
                if seat_upper != best_score {
                    return seat_upper < best_score;
                }
            }
            room_upper < best.scores.first.total
                || (room_upper == best.scores.first.total && self.cursor >= best.indices)
        };
        if loses(0, upper) {
            return Some(0);
        }
        for (s, &i) in self.cursor.iter().enumerate() {
            upper += i64::from(bounds.scores[s][i]) - i64::from(bounds.seat_max[s]);
            if loses(s + 1, upper) {
                return Some(s + 1);
            }
        }
        None
    }

    fn prunable_reward_prefix(&self, axis: usize, best: &Winner) -> Option<usize> {
        // Across all room grades, including nonmonotonic payouts from native integer arithmetic.
        let target = self.objective.reward_target();
        let mut upper = self.reward_ceiling(target);
        let incumbent = best.scores.reward_sum(axis, target);
        let loses = |n| n * (self.samples.len() as i128) < incumbent;
        if loses(upper) {
            return Some(0);
        }
        for (seat, &index) in self.cursor.iter().enumerate() {
            if target.is_some_and(|target| target != seat) {
                continue;
            }
            let max = self.candidates[seat][index].rewards.as_ref().unwrap().max(axis);
            upper += max - self.reward_maxima[seat];
            if loses(upper) {
                return Some(seat + 1);
            }
        }
        None
    }

    fn reward_ceiling(&self, target: Option<usize>) -> i128 {
        match target {
            Some(seat) => self.reward_maxima[seat],
            None => self.reward_maxima.iter().sum(),
        }
    }

    fn scan(&mut self, master: &Master) -> Result<(), String> {
        let n = self.candidates.len();
        let cut = self.best.as_ref().and_then(|best| match self.objective.reward_axis() {
            Some(axis) => self.prunable_reward_prefix(axis, best),
            None => self.bounds.as_ref().and_then(|bounds| self.prunable_prefix(bounds, best)),
        });
        let next = self.successor(cut.unwrap_or(n));
        if let Some(prefix_len) = cut {
            let mut block = if prefix_len == 0 {
                self.total.as_ref().unwrap().clone()
            } else {
                self.strides[prefix_len - 1].clone()
            };
            for s in prefix_len..n {
                block -= &self.strides[s] * self.cursor[s];
            }
            let seen = match &next {
                Some(end) => self.probes.range(self.cursor.clone()..end.clone()).count(),
                None => self.probes.range(self.cursor.clone()..).count(),
            };
            self.pruned += block - seen;
        } else if !self.probes.contains(&self.cursor)
            && !self.evaluate_sample(master, &self.cursor.clone())?
        {
            return Ok(());
        }
        if let Some(indices) = next {
            self.cursor = indices;
        } else {
            debug_assert_eq!(Some(&(&self.pruned + &self.evaluated)), self.total.as_ref());
            self.phase = Phase::Complete;
        }
        Ok(())
    }

    /// One cancellable replay or one Cartesian block. Advance replay cursors only on success.
    pub(crate) fn step_one(&mut self, master: &Master) -> Result<(), String> {
        let joint = self.pending_probe.is_none() && self.reward_probe.is_some();
        let probe = self.pending_probe.clone().or_else(|| self.reward_probe.clone()).or_else(|| {
            let &(s, i) = self.unplayed_seeds.first()?;
            let mut indices = self.probe_anchor()?.to_vec();
            indices[s] = i;
            Some(indices)
        });
        if let Some(indices) = probe {
            // Each probe introduces at least one previously unplayed candidate.
            debug_assert!(!self.probes.contains(&indices));
            if !self.evaluate_sample(master, &indices)? {
                return Ok(());
            }
            if joint {
                self.reward_probe = None;
            }
            self.unplayed_seeds.retain(|&(s, i)| indices[s] != i);
            self.probes.insert(indices);
            self.pending_probe = None;
            if self.total.as_ref() == Some(&self.evaluated) {
                self.phase = Phase::Complete;
            }
            return Ok(());
        }
        match self.phase {
            Phase::Bounds => self.next_bound(master),
            Phase::Search => self.scan(master),
            Phase::Inventory | Phase::Complete => Ok(()),
        }
    }

    pub(crate) fn response(&self) -> Value {
        let phase = match self.phase {
            Phase::Inventory => "inventory",
            Phase::Bounds => "bounds",
            Phase::Search => "search",
            Phase::Complete => "complete",
        };
        let upper = if self.complete() {
            self.best.as_ref().map_or(Value::Null, |best| best.scores.objective_value(self.objective))
        } else {
            // An open inventory or a partially bounded seat can still produce any native i32 score.
            let seat_ceiling = |s: usize| {
                self.bounds
                    .as_ref()
                    .filter(|b| s < b.seat)
                    .map_or(i32::MAX, |b| b.seat_max[s])
            };
            let room_ceiling = || {
                (0..self.candidates.len())
                    .map(|s| i64::from(seat_ceiling(s)))
                    .sum::<i64>()
            };
            match self.objective {
                Objective::MeanScore => json!(room_ceiling()),
                Objective::SeatMeanScore(seat) => json!(seat_ceiling(seat)),
                Objective::SsRate => json!(u8::from(room_ceiling() >= self.ss.unwrap())),
                Objective::EventPoints(target) | Objective::EventBadges(target) if !matches!(self.phase, Phase::Inventory) => {
                    json!(self.reward_ceiling(target) as f64 / 10_000.0)
                }
                Objective::EventPoints(_) | Objective::EventBadges(_) => Value::Null,
            }
        };
        let teams = self.best.as_ref().map(|best| {
            best.indices
                .iter()
                .enumerate()
                .map(|(s, &i)| {
                    let c = &self.candidates[s][i];
                    let mut team = json!({"team":c.formation.keys(&c.cards), "power":c.power, "score":best.scores.first.scores[s]});
                    if let Some(rewards) = &c.rewards {
                        team["reward"] = rewards.summary(&best.scores.rewards[s], best.scores.count);
                    }
                    team
                })
                .collect::<Vec<_>>()
        });
        let current = self.partial.as_ref().map_or(0, |scores| scores.count);
        let room_replays = &self.evaluated * self.samples.len() + current;
        let mut result = json!({
            "phase":phase, "complete":self.complete(), "upperBound":upper,
            "candidateCounts":self.candidates.iter().map(Vec::len).collect::<Vec<_>>(),
            "totalCombinations":self.total.as_ref().map(count), "evaluated":count(&self.evaluated),
            "pruned":count(&self.pruned), "boundReplays":count(&self.bound_replays),
            "teams":teams, "room":self.best.as_ref().map(|best| &best.scores.first),
            "statistics":self.best.as_ref().map(|best| best.scores.statistics(self.ss)),
            "sampleProgress":{"sampleCount":self.samples.len(), "completedForCurrentCombination":current,
                "roomReplays":count(&room_replays)}
        });
        if let Objective::SeatMeanScore(_) = self.objective {
            result["lowerBound"] = self.best.as_ref().map_or(Value::Null, |best| {
                best.scores.objective_value(self.objective)
            });
        }
        if self.gate.is_some() || self.objective.reward_target().is_some() {
            result["rewardValue"] = self.best.as_ref().map_or(Value::Null, |best| {
                best.scores.objective_value(self.objective)
            });
        }
        if let Some(gate) = self.gate {
            let hits = self.best.as_ref().map(|best| best.scores.grade_hits);
            let status = match (gate.validation, self.complete(), hits) {
                (true, false, _) => "validating",
                (true, true, Some(n)) if n >= gate.required_hits => "validationPassed",
                (true, true, _) => "validationFailed",
                (false, _, Some(_)) => "qualified",
                (false, true, None) => "infeasible",
                (false, false, None) => "searching",
            };
            result["gradeResult"] = json!({
                "status":status, "roomThreshold":gate.room_threshold, "hits":hits,
                "sampleCount":self.samples.len(), "requiredHits":gate.required_hits
            });
        }
        result
    }
}
