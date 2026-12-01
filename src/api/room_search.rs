//! Owned formations for single-chart cooperative Gekiso rooms.
mod inventory_cursor;
mod reward;
pub(crate) mod solver;
pub(super) use inventory_cursor::{Cursor, Visit};
pub(super) use reward::EventRoom;
use crate::{
    full::conditions::Performer,
    gekiso::{room, Chart},
    master::Master,
    power::{self, BoxCards, Music, Player},
    search::{self, Constraints, Team},
};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

pub struct Candidate {
    /// Owned instance keys in engine team format. The leader occupies slot zero.
    pub team: Value,
    pub deck: Vec<Performer>,
    pub power: i32,
}

impl Candidate {
    pub fn seat(&self, order_index: usize, seed: i32) -> room::Seat<'_> {
        room::Seat {
            deck: &self.deck,
            power: self.power,
            order_index,
            seed,
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Formation {
    members: [usize; 5],
    snaps: [i32; 5],
}

impl Formation {
    fn from_team(team: &Team) -> Self {
        Self {
            members: team
                .members
                .as_slice()
                .try_into()
                .expect("five member slots"),
            snaps: team
                .snaps
                .as_slice()
                .try_into()
                .expect("five snapshot slots"),
        }
    }

    fn keys(&self, cards: &BoxCards) -> Value {
        json!({
            "leader": cards.members[self.members[0]].key,
            "members": self.members.map(|i| &cards.members[i].key),
            "snaps": self.snaps.map(|i| usize::try_from(i).ok().map(|i| &cards.snaps[i].key)),
        })
    }
}

/// Most inventory candidates never enter an early room probe. Keep their owned
/// indices, then build a deck on first replay and owned keys on result output.
pub(crate) struct SearchCandidate {
    cards: Arc<BoxCards>,
    formation: Formation,
    power: i32,
    power_seed_order: Option<u8>,
    rewards: Option<reward::Payouts>,
    deck: OnceLock<Vec<Performer>>,
}

impl SearchCandidate {
    fn tie_order(&self) -> (u8, &Formation) {
        // The original inventory emits power seeds first, then members and snap slots in DFS order.
        (self.power_seed_order.unwrap_or(u8::MAX), &self.formation)
    }

    fn performers(&self, master: &Master) -> Vec<Performer> {
        self.formation
            .members
            .iter()
            .zip(self.formation.snaps)
            .map(|(&m, s)| {
                let snap = usize::try_from(s).ok().map(|i| &self.cards.snaps[i]);
                Performer::from_member(master, &self.cards.members[m], snap)
            })
            .collect()
    }

    fn seat(&self, master: &Master, order_index: usize, seed: i32) -> room::Seat<'_> {
        room::Seat {
            deck: self.deck.get_or_init(|| self.performers(master)),
            power: self.power,
            order_index,
            seed,
        }
    }

    fn materialize(self, master: &Master) -> Candidate {
        Candidate {
            team: self.formation.keys(&self.cards),
            deck: self.performers(master),
            power: self.power,
        }
    }
}

struct Inventory {
    cards: Arc<BoxCards>,
    limits: Constraints,
    unbound_snaps: Vec<i32>,
    player: Player,
    music: Music,
    reward_route: Option<crate::event::Route>,
}

struct PreparedMembers {
    bases: Vec<power::SlotBase>,
    power: i64,
    bonus: [f64; 2],
}

impl Inventory {
    fn prepare_members(&self, master: &Master, indices: &[usize]) -> PreparedMembers {
        let members: Vec<_> = indices
            .iter()
            .map(|&i| self.cards.members[i].clone())
            .collect();
        let percents = power::leader_percents(
            master,
            &power::leader_profile(master, &members[0]),
            &members,
            0,
            Some(&self.music),
        );
        let bases: Vec<_> = members
            .iter()
            .map(|m| power::slot_base(master, &self.player, m, Some(&self.music), 0))
            .collect();
        let power = bases
            .iter()
            .zip(percents)
            .map(|(base, percent)| base.fixed_points + power::leader_points(base, &percent))
            .sum();
        let bonus = self.reward_route.as_ref().map_or([0.0; 2], |route| {
            [0, 1].map(|kind| {
                members
                    .iter()
                    .map(|m| f64::from(power::member_event_percent(&route.effects, m, kind)))
                    .sum()
            })
        });
        PreparedMembers {
            bases,
            power,
            bonus,
        }
    }

    fn prepare_assignment(
        &self,
        master: &Master,
        team: &Team,
        members: &PreparedMembers,
    ) -> Result<SearchCandidate, String> {
        let mut power = members.power;
        let mut bonus = members.bonus;
        for (slot, &index) in team.snaps.iter().enumerate() {
            let Ok(i) = usize::try_from(index) else {
                continue;
            };
            let snap = &self.cards.snaps[i];
            let member = &self.cards.members[team.members[slot]];
            power += power::snap_points(master, &members.bases[slot], member, Some(snap), 0);
            if let Some(route) = &self.reward_route {
                for (kind, value) in bonus.iter_mut().enumerate() {
                    *value +=
                        f64::from(power::snap_event_percent(&route.effects, snap, kind as i32));
                }
            }
        }
        let rewards = self
            .reward_route
            .as_ref()
            .map(|route| reward::Payouts::new(route, bonus));
        Ok(SearchCandidate {
            rewards,
            cards: Arc::clone(&self.cards),
            formation: Formation::from_team(team),
            power_seed_order: None,
            deck: OnceLock::new(),
            power: i32::try_from(power).map_err(|_| "room-team-power-overflow")?,
        })
    }

    fn prepare(&self, master: &Master, team: &Team) -> Result<SearchCandidate, String> {
        self.prepare_assignment(master, team, &self.prepare_members(master, &team.members))
    }
}

fn inventory(master: &Master, song_id: i32, seat: &Value) -> Result<Inventory, String> {
    let mut cards = super::owned_box(master, seat)?;
    if !cards.unknown.is_empty() {
        return Err(format!(
            "unresolved room inventory cards: {}",
            cards.unknown.join(", ")
        ));
    }
    fn duplicate_keys<'a>(mut keys: impl Iterator<Item = &'a str>) -> bool {
        let mut seen = std::collections::HashSet::new();
        keys.any(|key| !seen.insert(key))
    }
    if duplicate_keys(cards.members.iter().map(|m| m.key.as_str()))
        || duplicate_keys(cards.snaps.iter().map(|s| s.key.as_str()))
    {
        return Err("duplicate card instance key in room inventory".into());
    }
    cards.members.sort_by(|a, b| {
        (a.card.character_id, a.card.id, &a.key).cmp(&(b.card.character_id, b.card.id, &b.key))
    });
    cards
        .snaps
        .sort_by(|a, b| (a.card.id, &a.key).cmp(&(b.card.id, &b.key)));
    let constraints = &seat["constraints"];
    let mut bindings = std::collections::BTreeMap::new();
    for pair in crate::master::rows(&constraints["bindings"]) {
        if let Some(member) = pair[0].as_str() {
            if bindings
                .insert(member, &pair[1])
                .is_some_and(|prev| prev != &pair[1])
            {
                return Err(format!("conflicting room snap bindings for {member}"));
            }
        }
    }
    let limits = super::constraints(master, constraints, &cards.members, &cards.snaps);
    if limits.min_bonus.is_some_and(|v| v > 0.0) {
        return Err("event bonus constraints are unavailable in a gekiso room".into());
    }
    let available = (0..cards.snaps.len()).filter(|i| {
        !limits.no_snaps
            && !limits.excluded_snaps.contains(i)
            && !limits.bindings.values().any(|&locked| locked == *i as i32)
    });
    let unbound_snaps = std::iter::once(-1)
        .chain(available.map(|i| i as i32))
        .collect();
    Ok(Inventory {
        cards: Arc::new(cards),
        limits,
        unbound_snaps,
        player: power::player_state(master, &seat["player"]),
        music: power::music_view(master, song_id, None)?,
        reward_route: None,
    })
}

/// Uses the existing inventory request format and resolves growth and account bonuses per seat.
/// No candidate ranking or pruning based on individual strength is performed.
pub fn candidates(master: &Master, song_id: i32, seat: &Value) -> Result<Vec<Candidate>, String> {
    let mut cursor = Cursor::new(master, song_id, seat)?;
    let mut candidates = Vec::new();
    loop {
        match cursor.advance(master)? {
            Visit::Candidate(candidate) | Visit::Seed(candidate) => {
                candidates.push(candidate.materialize(master))
            }
            Visit::Advanced => {}
            Visit::Finished => break,
        }
    }
    Ok(candidates)
}

/// Resolve one selected team from its owner's inventory without generating alternatives.
pub(super) fn fixed_candidate(
    master: &Master,
    song_id: i32,
    request: &Value,
    team: &Value,
) -> Result<Candidate, String> {
    Ok(event_candidate(master, song_id, request, team, None)?.materialize(master))
}

pub(super) fn event_candidate(
    master: &Master,
    song_id: i32,
    request: &Value,
    team: &Value,
    reward_route: Option<crate::event::Route>,
) -> Result<SearchCandidate, String> {
    let mut inventory = inventory(master, song_id, request)?;
    inventory.reward_route = reward_route;
    let selected = resolve_team(&inventory, team)?;
    inventory.prepare(master, &selected)
}

fn resolve_team(inventory: &Inventory, team: &Value) -> Result<Team, String> {
    let cards = &inventory.cards;
    if !["members", "snaps"]
        .iter()
        .all(|&field| team[field].as_array().is_some_and(|slots| slots.len() == 5))
    {
        return Err("selected team must list five member and snap slots".into());
    }
    let mut selected = super::team_from_keys(team, &cards.members, &cards.snaps)
        .ok_or("expected five owned members and five owned or empty snap slots")?;
    if let Some(leader) = team.get("leader") {
        let position = selected
            .members
            .iter()
            .position(|&i| Some(cards.members[i].key.as_str()) == leader.as_str())
            .ok_or("selected leader must be on the team")?;
        selected.members[..=position].rotate_right(1);
        selected.snaps[..=position].rotate_right(1);
    }
    if !search::valid_seed(&cards.members, &cards.snaps, &inventory.limits, &selected) {
        return Err("selected team violates formation or inventory constraints".into());
    }
    Ok(selected)
}

pub(super) fn excluded_team(
    master: &Master,
    song_id: i32,
    owner: &Value,
    team: &Value,
) -> Result<Formation, String> {
    if team.get("leader").and_then(Value::as_str).is_none()
        || team.as_object().is_none_or(|fields| fields.len() != 3)
    {
        return Err("expected leader, members and snaps from the selected team".into());
    }
    let inventory = inventory(master, song_id, owner)?;
    let selected = resolve_team(&inventory, team)?;
    if let Some(lock) = owner.get("lockedTeam").filter(|v| !v.is_null()) {
        let locked = resolve_team(&inventory, lock)?;
        if selected.members != locked.members || selected.snaps != locked.snaps {
            return Err("formation differs from the locked team".into());
        }
    } else if !selected.members[1..].is_sorted() {
        // Free seats enumerate nonleaders in increasing owned-inventory order.
        return Err("member order is not a searchable formation for this seat".into());
    }
    Ok(Formation::from_team(&selected))
}

pub struct Solution {
    pub indices: [usize; 2],
    pub replay: room::Replay,
    pub evaluated: usize,
}

/// Enumerates the Cartesian product; equal totals retain the first legal pair.
pub fn solve(
    master: &Master,
    chart: &Chart,
    candidates: [&[Candidate]; 2],
    order_indices: [usize; 2],
    seeds: [i32; 2],
) -> Result<Solution, String> {
    let mut best: Option<([usize; 2], room::Replay)> = None;
    let mut evaluated = 0;
    for (i, a) in candidates[0].iter().enumerate() {
        for (j, b) in candidates[1].iter().enumerate() {
            let replay = room::replay(
                master,
                chart,
                [
                    a.seat(order_indices[0], seeds[0]),
                    b.seat(order_indices[1], seeds[1]),
                ],
            )?;
            evaluated += 1;
            if best
                .as_ref()
                .is_none_or(|(_, current)| replay.total > current.total)
            {
                best = Some(([i, j], replay));
            }
        }
    }
    let (indices, replay) = best.ok_or_else(|| {
        let seat = if candidates[0].is_empty() { 1 } else { 2 };
        format!("seat {seat} has no legal formation")
    })?;
    Ok(Solution {
        indices,
        replay,
        evaluated,
    })
}
