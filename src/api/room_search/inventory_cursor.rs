use super::{inventory, search, Inventory, Master, PreparedMembers, SearchCandidate, Team, Value};

pub(crate) enum Visit {
    Advanced,
    Candidate(SearchCandidate),
    Seed(SearchCandidate),
    Finished,
}

/// Depths 0..5 choose members (leader first). Depths 5..10 equip their snapshots.
/// The next index at every depth survives a time slice, including rejected branches.
pub(crate) struct Cursor {
    inventory: Inventory,
    team: Team,
    prepared_members: Option<PreparedMembers>,
    next: [usize; 10],
    depth: usize,
    seeds: Vec<Seed>,
    emitted_seeds: usize,
    reward_seed: Option<usize>,
}

struct Seed {
    team: Team,
    power_order: Option<u8>,
}

impl Cursor {
    pub(crate) fn new(master: &Master, song_id: i32, owner: &Value) -> Result<Self, String> {
        Ok(Self {
            inventory: inventory(master, song_id, owner)?,
            team: Team {
                members: Vec::with_capacity(5),
                snaps: Vec::with_capacity(5),
            },
            prepared_members: None,
            next: [0; 10],
            depth: 0,
            seeds: Vec::new(),
            emitted_seeds: 0,
            reward_seed: None,
        })
    }

    pub(crate) fn with_reward_route(mut self, route: Option<crate::event::Route>) -> Self {
        self.inventory.reward_route = route;
        self
    }

    /// Try well-equipped alternatives early when the very first lineup alone has a wide
    /// snapshot search. The ordinary cursor still visits all legal formations.
    pub(crate) fn seed_large_box(mut self, master: &Master, reward_kind: Option<i32>) -> Self {
        if self.inventory.unbound_snaps.len() > 5 && self.inventory.cards.members.len() > 5 {
            (self.seeds, self.reward_seed) = self.inventory.seeds(master, reward_kind);
        }
        self
    }

    pub(crate) fn reward_seed_index(&self) -> Option<usize> {
        self.reward_seed
    }

    fn backtrack(&mut self) -> Visit {
        if self.depth == 0 {
            return Visit::Finished;
        }
        self.depth -= 1;
        if self.depth < 5 {
            self.team.members.pop();
            self.prepared_members = None;
        } else {
            self.team.snaps.pop();
        }
        Visit::Advanced
    }

    pub(crate) fn advance(&mut self, master: &Master) -> Result<Visit, String> {
        if let Some(seed) = self.seeds.get(self.emitted_seeds) {
            let mut candidate = self.inventory.prepare(master, &seed.team)?;
            candidate.power_seed_order = seed.power_order;
            self.emitted_seeds += 1;
            return Ok(Visit::Seed(candidate));
        }
        let index = self.next[self.depth];
        let inv = &self.inventory;
        let members = &inv.cards.members;
        if self.depth < 5 {
            let Some(member) = members.get(index) else {
                return Ok(self.backtrack());
            };
            self.next[self.depth] += 1;
            if (self.depth == 0
                && inv
                    .limits
                    .leader
                    .is_some_and(|leader| leader != index as i32))
                || inv.limits.excluded_members.contains(&index)
                || self
                    .team
                    .members
                    .iter()
                    .any(|&i| members[i].card.character_id == member.card.character_id)
            {
                return Ok(Visit::Advanced);
            }
            self.team.members.push(index);
            self.depth += 1;
            // Nonleaders choose increasing inventory indices. Any member may follow the leader.
            self.next[self.depth] = if (2..5).contains(&self.depth) {
                index + 1
            } else {
                0
            };
            if self.depth == 5
                && inv
                    .limits
                    .required_members
                    .iter()
                    .chain(inv.limits.bindings.keys())
                    .any(|member| !self.team.members.contains(member))
            {
                return Ok(self.backtrack());
            }
            return Ok(Visit::Advanced);
        }
        let slot = self.depth - 5;
        let choices = inv
            .limits
            .bindings
            .get(&self.team.members[slot])
            .map_or(inv.unbound_snaps.as_slice(), std::slice::from_ref);
        let Some(&snap) = choices.get(index) else {
            return Ok(self.backtrack());
        };
        self.next[self.depth] += 1;
        if snap >= 0 && self.team.snaps.contains(&snap) {
            return Ok(Visit::Advanced);
        }
        self.team.snaps.push(snap);
        if slot < 4 {
            self.depth += 1;
            self.next[self.depth] = 0;
            return Ok(Visit::Advanced);
        }
        let seeded = self
            .seeds
            .iter()
            .any(|s| s.team.members == self.team.members && s.team.snaps == self.team.snaps);
        let result =
            if !seeded && search::valid_seed(members, &inv.cards.snaps, &inv.limits, &self.team) {
                let prepared = self
                    .prepared_members
                    .get_or_insert_with(|| inv.prepare_members(master, &self.team.members));
                inv.prepare_assignment(master, &self.team, prepared)
                    .map(Visit::Candidate)
            } else {
                Ok(Visit::Advanced)
            };
        self.team.snaps.pop();
        result
    }
}

impl Inventory {
    fn seeds(&self, master: &Master, reward_kind: Option<i32>) -> (Vec<Seed>, Option<usize>) {
        use crate::power::{member_event_percent, slot_base, snap_event_percent, snap_points};
        use std::cmp::Reverse;

        let cards = &self.cards;
        let limits = &self.limits;
        let bases: Vec<_> = cards
            .members
            .iter()
            .map(|m| slot_base(master, &self.player, m, Some(&self.music), 0))
            .collect();
        let mut by_power: Vec<_> = (0..cards.members.len())
            .filter(|i| !limits.excluded_members.contains(i))
            .collect();
        by_power.sort_by_key(|&i| Reverse(bases[i].fixed_points));
        let mut required = limits.required_members.clone();
        required.extend(limits.bindings.keys().copied());
        required.sort_unstable();
        required.dedup();
        let form = |order: &[usize], offset: usize, snap_bonus: &[i32]| {
            let leader = limits.leader.map_or(*order.get(offset)?, |i| i as usize);
            if leader >= cards.members.len() {
                return None;
            }
            let mut members = vec![leader];
            // Required cards get the first available slots. The offset explores other members
            // and leaders before a single five-card lineup exhausts its snapshot assignments.
            for &i in required
                .iter()
                .chain(order.iter().cycle().skip(offset).take(order.len()))
            {
                if members.len() == 5 {
                    break;
                }
                if members.iter().all(|&j| {
                    cards.members[i].card.character_id != cards.members[j].card.character_id
                }) {
                    members.push(i);
                }
            }
            if members.len() != 5 {
                return None;
            }
            members[1..].sort_unstable();
            let mut snaps: Vec<_> = members
                .iter()
                .map(|m| limits.bindings.get(m).copied().unwrap_or(-1))
                .collect();
            for (slot, &member) in members.iter().enumerate() {
                if limits.bindings.contains_key(&member) {
                    continue;
                }
                let available = self
                    .unbound_snaps
                    .iter()
                    .copied()
                    .filter(|&s| s >= 0 && !snaps.contains(&s));
                if let Some(snap) = available.max_by_key(|&s| {
                    (
                        limits.required_snaps.contains(&(s as usize)),
                        snap_bonus.get(s as usize).copied().unwrap_or(0),
                        snap_points(
                            master,
                            &bases[member],
                            &cards.members[member],
                            Some(&cards.snaps[s as usize]),
                            0,
                        ),
                        Reverse(s),
                    )
                }) {
                    snaps[slot] = snap;
                }
            }
            let team = Team { members, snaps };
            search::valid_seed(&cards.members, &cards.snaps, limits, &team).then_some(team)
        };
        let same = |a: &Team, b: &Team| a.members == b.members && a.snaps == b.snaps;
        let mut seeds: Vec<Seed> = Vec::new();
        for offset in 0..by_power.len().min(5) {
            if let Some(team) = form(&by_power, offset, &[]) {
                if !seeds.iter().any(|s| same(&s.team, &team)) {
                    seeds.push(Seed {
                        team,
                        power_order: Some(seeds.len() as u8),
                    });
                }
            }
        }
        let mut reward_seed = None;
        if let (Some(route), Some(kind)) = (&self.reward_route, reward_kind) {
            // A proposal only: the gate and incumbent still use the full room replay.
            by_power.sort_by_cached_key(|&i| {
                let bonus = member_event_percent(&route.effects, &cards.members[i], kind);
                Reverse(i128::from(bases[i].fixed_points) * (10_000 + i128::from(bonus)))
            });
            let snap_bonus: Vec<_> = cards
                .snaps
                .iter()
                .map(|s| snap_event_percent(&route.effects, s, kind))
                .collect();
            if let Some(team) = form(&by_power, 0, &snap_bonus) {
                let existing = seeds.iter().position(|s| same(&s.team, &team));
                if existing != Some(0) {
                    let seed = existing.map_or_else(
                        || Seed { team, power_order: None },
                        |index| seeds.remove(index),
                    );
                    let index = seeds.len().min(1);
                    seeds.insert(index, seed);
                    reward_seed = Some(index);
                }
            }
        }
        (seeds, reward_seed)
    }
}
