//! Tick stages and piston movement. The disk format stays independent of the
//! per-tick power cache and chunk schedule.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use crate::debug::{Link, MoveOverlay, StepInfo, TickTrace};
use crate::{Block, Coord, Error, Flyer, Kind};

type Chunk = (i64, i64);

/// Keeps explosion randomness separate from the piston-order stream.
const EXPLOSION_SEED_SALT: u64 = 0xe7037ed1a0b428db;
const TNT_POWER: f64 = 4.0;
/// Primed TNT gravity and drag, per game tick.
const TNT_GRAVITY: f64 = 0.04;
const TNT_DRAG: f64 = 0.98;
const GAME_TICKS_PER_STEP: usize = 2;
/// Width and height of the primed TNT collision box.
const TNT_SIZE: f64 = 0.98;
/// Slack for rounding when testing which cells the box touches.
const COLLISION_EPSILON: f64 = 1e-7;
/// Upward and horizontal speed of newly dispensed TNT, blocks per game tick.
const TNT_LAUNCH_VY: f64 = 0.2;
const TNT_LAUNCH_SPEED: f64 = 0.02;
/// Keeps launch angles separate from the other random streams.
const LAUNCH_SEED_SALT: u64 = 0x8ebc6af09c88c6e3;
/// Height of the blast centre above the bottom of the TNT.
const BLAST_HEIGHT: f64 = 0.06125;
const RAY_STEP: f64 = 0.3;
const RAY_DECAY: f64 = 0.225;

/// Bedrock blast resistance, as listed on minecraft.wiki. A block being moved
/// is a "moving block" there, whatever it carries.
fn blast_resistance(block: Block) -> f64 {
    if block.moving() {
        return 0.0;
    }
    match block.kind() {
        Kind::Slime | Kind::Honey => 0.0,
        Kind::Glass => 0.3,
        Kind::GlazedTerracotta => 1.4,
        Kind::Piston | Kind::PistonArm => 1.5,
        Kind::Chest => 2.5,
        Kind::Observer => 3.0,
        Kind::Dispenser => 3.5,
        Kind::Hopper => 4.8,
        // The rod is a lightning rod.
        Kind::SmoothStone | Kind::RedstoneBlock | Kind::Rod => 6.0,
    }
}

const DIRECTIONS: [(i64, i64, i64); 6] = [
    (1, 0, 0),
    (-1, 0, 0),
    (0, 1, 0),
    (0, -1, 0),
    (0, 0, 1),
    (0, 0, -1),
];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TickReport {
    pub powered_pistons: usize,
    pub chunks_ticked: usize,
    pub extension_attempts: usize,
    pub extensions_started: usize,
    pub extension_failures: usize,
    pub extensions_finished: usize,
    pub retractions_started: usize,
    pub retractions_finished: usize,
    pub blocks_moved: usize,
    pub hopper_transfers: usize,
    pub tnt_dispensed: usize,
    pub tnt_detonations: usize,
}

/// One idealized +X input stroke. `input` is the occupied first block, not an
/// actuator coordinate; the simulator discovers the complete moved set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PrescribedMove {
    pub input: Coord,
    pub max_load: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrescribedOrder {
    BeforeNatural,
    AfterNatural,
    /// Synthetic stress schedule that inserts prescribed inputs into shuffled
    /// natural piston visits. This does not model a physical driver cadence.
    Interleaved,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrescribedFailure {
    MissingInput,
    MovingInput,
    Blocked,
    LoadExceeded { discovered: usize, limit: u64 },
    OverlapsActiveOwner,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrescribedOutcome {
    Moved { blocks: usize },
    Failed(PrescribedFailure),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrescribedActionResult {
    pub id: u64,
    pub input: Coord,
    pub outcome: PrescribedOutcome,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrescribedTickReport {
    pub natural: TickReport,
    pub order: PrescribedOrder,
    /// Derived local scheduling seed for replaying interleaved event placement.
    /// Legacy before/after schedules leave this absent.
    pub schedule_seed: Option<u64>,
    pub settled: Vec<u64>,
    pub actions: Vec<PrescribedActionResult>,
}

#[derive(Clone, Debug)]
struct PendingPrescribedMove {
    id: u64,
    input: Coord,
    destinations: Vec<Coord>,
}

/// Opt-in wrapper for prescribed input motion. Pending ownership is transient
/// and never added to the ordinary Flyer or its disk representation.
pub struct PrescribedSession {
    flyer: Flyer,
    pending: Vec<PendingPrescribedMove>,
    next_id: u64,
}

impl PrescribedSession {
    pub fn new(flyer: Flyer) -> Self {
        Self {
            flyer,
            pending: Vec::new(),
            next_id: 0,
        }
    }

    /// Expose the underlying flyer only when no external settlement is pending.
    pub fn settled_flyer(&self) -> Option<&Flyer> {
        self.pending.is_empty().then_some(&self.flyer)
    }

    /// Create a trace snapshot without exposing the underlying flyer.
    pub fn new_trace(&self) -> TickTrace {
        TickTrace::new(&self.flyer)
    }

    pub fn has_pending_moves(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn pending_moves(&self) -> Vec<(u64, Coord, Vec<Coord>)> {
        self.pending
            .iter()
            .map(|move_| (move_.id, move_.input, move_.destinations.clone()))
            .collect()
    }

    pub fn into_flyer(self) -> Result<Flyer, Self> {
        if self.pending.is_empty() {
            Ok(self.flyer)
        } else {
            Err(self)
        }
    }

    pub fn tick(
        &mut self,
        moves: &[PrescribedMove],
        order: PrescribedOrder,
    ) -> Result<PrescribedTickReport, Error> {
        self.tick_inner(moves, order, None, 0)
    }

    pub fn tick_traced(
        &mut self,
        moves: &[PrescribedMove],
        order: PrescribedOrder,
        trace: &mut TickTrace,
        tick: usize,
    ) -> Result<PrescribedTickReport, Error> {
        self.tick_inner(moves, order, Some(trace), tick)
    }

    fn tick_inner(
        &mut self,
        moves: &[PrescribedMove],
        order: PrescribedOrder,
        trace: Option<&mut TickTrace>,
        tick: usize,
    ) -> Result<PrescribedTickReport, Error> {
        let mut actions = Vec::new();
        let mut settled = Vec::new();
        let mut prescribed = PrescribedTick {
            moves,
            order,
            pending: &mut self.pending,
            next_id: &mut self.next_id,
            actions: &mut actions,
            settled: &mut settled,
            schedule_seed: None,
        };
        let natural = self
            .flyer
            .tick_inner(trace, tick, Some(&mut prescribed), false)?;
        Ok(PrescribedTickReport {
            natural,
            order,
            schedule_seed: prescribed.schedule_seed,
            settled,
            actions,
        })
    }
}

struct PrescribedTick<'a> {
    moves: &'a [PrescribedMove],
    order: PrescribedOrder,
    pending: &'a mut Vec<PendingPrescribedMove>,
    next_id: &'a mut u64,
    actions: &'a mut Vec<PrescribedActionResult>,
    settled: &'a mut Vec<u64>,
    schedule_seed: Option<u64>,
}

fn order_name(order: PrescribedOrder) -> &'static str {
    match order {
        PrescribedOrder::BeforeNatural => "before_natural",
        PrescribedOrder::AfterNatural => "after_natural",
        PrescribedOrder::Interleaved => "interleaved",
    }
}

#[derive(Clone, Copy)]
enum Detection {
    Legacy,
    CTick,
    PTick,
}

struct TickContext {
    powered: HashSet<Coord>,
    pistons_by_chunk: BTreeMap<Chunk, BTreeSet<Coord>>,
    /// Cells with a block update observers can see this tick. Clearing a
    /// `moving` flag and changing container contents are not updates.
    updates: HashSet<Coord>,
}

impl TickContext {
    fn add_piston(&mut self, flyer: &Flyer, pos: Coord) {
        self.pistons_by_chunk
            .entry(flyer.world_chunk(pos))
            .or_default()
            .insert(pos);
    }

    fn remove_piston(&mut self, flyer: &Flyer, pos: Coord) {
        let chunk = flyer.world_chunk(pos);
        if let Some(positions) = self.pistons_by_chunk.get_mut(&chunk) {
            positions.remove(&pos);
            if positions.is_empty() {
                self.pistons_by_chunk.remove(&chunk);
            }
        }
        self.powered.remove(&pos);
    }
}

/// Local SplitMix64 used for shuffling. Only one draw from Flyer's stored RNG
/// is consumed per tick; derived shuffles cannot depend on earlier outcomes.
struct ShuffleRng(u64);

impl ShuffleRng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
        value ^ (value >> 31)
    }
}

fn shuffle<T>(items: &mut [T], seed: u64) {
    let mut rng = ShuffleRng(seed);
    shuffle_with_rng(items, &mut rng);
}

fn shuffle_with_rng<T>(items: &mut [T], rng: &mut ShuffleRng) {
    for end in (1..items.len()).rev() {
        let index = (rng.next() % (end as u64 + 1)) as usize;
        items.swap(end, index);
    }
}

fn offset(pos: Coord, direction: (i64, i64, i64)) -> Option<Coord> {
    Some(Coord::new(
        pos.x.checked_add(direction.0)?,
        pos.y.checked_add(direction.1)?,
        pos.z.checked_add(direction.2)?,
    ))
}

fn opposite(direction: (i64, i64, i64)) -> (i64, i64, i64) {
    (-direction.0, -direction.1, -direction.2)
}

fn is_solid(block: Block) -> bool {
    !block.moving()
        && matches!(
            block.kind(),
            Kind::Slime | Kind::Honey | Kind::SmoothStone | Kind::GlazedTerracotta
        )
}

fn immovable(pos: Coord, block: Block, owner: Option<Coord>) -> bool {
    owner == Some(pos)
        || block.moving()
        || block.kind() == Kind::PistonArm
        || matches!(block.kind(), Kind::Hopper | Kind::Chest)
        || (block.kind() == Kind::Piston && block.state() != 0)
}

fn adheres(sticky: Kind, neighbor: Kind) -> bool {
    if neighbor == Kind::GlazedTerracotta {
        return false;
    }
    !matches!(
        (sticky, neighbor),
        (Kind::Slime, Kind::Honey) | (Kind::Honey, Kind::Slime)
    )
}

impl Flyer {
    /// Relative world chunk, accounting for the flyer's X/Z position modulo 16.
    /// Disk subchunks are aligned to local coordinates and need not match this.
    pub fn world_chunk(&self, pos: Coord) -> Chunk {
        let x = (pos.x as i128 + self.phase_x as i128).div_euclid(16);
        let z = (pos.z as i128 + self.phase_z as i128).div_euclid(16);
        (x as i64, z as i64)
    }

    /// Execute one power stage followed by one shuffled piston stage.
    pub fn tick(&mut self) -> Result<TickReport, Error> {
        self.tick_inner(None, 0, None, false)
    }

    /// Execute one tick while recording inspectable, in-memory viewer steps.
    pub fn tick_traced(&mut self, trace: &mut TickTrace, tick: usize) -> Result<TickReport, Error> {
        self.tick_inner(Some(trace), tick, None, false)
    }

    /// Execute game tick `gt` (counted from 1) in bedrock20 timing, at 20 game
    /// ticks per second. Odd P-ticks only change observers. Even C-tick work
    /// matches one `tick`, apart from observer timing.
    pub fn tick_bedrock20(&mut self, gt: usize) -> Result<TickReport, Error> {
        if gt % 2 == 1 {
            self.observer_p_tick(gt);
            return Ok(TickReport::default());
        }
        self.tick_inner(None, gt, None, true)
    }

    /// `tick_bedrock20` while recording viewer steps.
    pub fn tick_bedrock20_traced(
        &mut self,
        trace: &mut TickTrace,
        gt: usize,
    ) -> Result<TickReport, Error> {
        if gt % 2 == 1 {
            if self.observer_p_tick(gt) {
                trace.capture(
                    self,
                    StepInfo {
                        title: format!("Tick {gt} · observers"),
                        stage: "observer",
                        tick: gt,
                        ..StepInfo::default()
                    },
                );
            }
            return Ok(TickReport::default());
        }
        self.tick_inner(Some(trace), gt, None, true)
    }

    /// A bedrock20 P-tick: observers in their second lit tick turn off, due
    /// ones turn on, and watchers of those turning on detect it. Returns
    /// whether anything changed.
    fn observer_p_tick(&mut self, gt: usize) -> bool {
        let blocks = self.blocks();
        // Observers lit before the run started turn on at GT 1. Timing bits
        // mean this is a reloaded run, whose watchers already know.
        let initial = gt == 1
            && !blocks
                .iter()
                .any(|(_, block)| block.held() || block.pending());
        let mut turned_on = HashSet::new();
        let mut changed = false;
        for (pos, block) in blocks {
            if block.kind() != Kind::Observer {
                continue;
            }
            let mut next = block;
            if block.held() {
                next = next.with_powered(false);
            } else if block.powered() {
                next = next.with_observer_timing(true, block.due());
                if initial {
                    turned_on.insert(pos);
                }
            }
            // A moving observer emits nothing, so a due pulse waits for it to land.
            if block.due() && !block.moving() {
                next = next.with_powered(true).with_observer_timing(false, false);
                turned_on.insert(pos);
            }
            if block.queued() {
                next = next
                    .with_observer_timing(next.held(), true)
                    .with_queued(false);
            }
            if next != block {
                self.set(pos, next);
                changed = true;
            }
        }
        self.trigger_observers(&turned_on, Detection::PTick) || changed
    }

    /// Legacy ticks accept states saved during bedrock20 playback: held
    /// observers turn off and pending ones light.
    fn advance_observers(&mut self) {
        for (pos, block) in self.blocks() {
            if !block.held() && !block.pending() {
                continue;
            }
            let powered = block.pending() || (block.powered() && !block.held());
            let block = Block::observer(block.direction(), powered, block.moving())
                .expect("valid direction");
            self.set(pos, block);
        }
    }

    fn tick_inner(
        &mut self,
        mut trace: Option<&mut TickTrace>,
        tick: usize,
        mut prescribed: Option<&mut PrescribedTick<'_>>,
        bedrock20: bool,
    ) -> Result<TickReport, Error> {
        let mut report = TickReport::default();
        let mut updates = HashSet::new();
        let mut landed_observers = HashSet::new();
        if !bedrock20 {
            self.advance_observers();
        }
        let destroyed = self.tick_primed_tnt(&mut report, &mut updates)?;
        if let Some(state) = prescribed.as_deref_mut() {
            for movement in state.pending.iter_mut() {
                movement.destinations.retain(|pos| !destroyed.contains(pos));
            }
        }
        self.tick_containers(&mut report, &mut updates)?;
        let powered = self.power_stage(&mut updates, bedrock20);
        report.powered_pistons = powered.len();

        // Moving pistons retain angry, including when they have no power.
        for (pos, block) in self.blocks() {
            if block.kind() == Kind::Piston && !block.moving() && !powered.contains(&pos) {
                self.set(
                    pos,
                    Block::piston(
                        block.direction(),
                        block.sticky(),
                        false,
                        block.state(),
                        false,
                    )?
                    .with_starting(block.starting()),
                );
            }
        }

        // External moves complete after this snapshot, so observer pulses are
        // available to the next tick's power stage.
        if let Some(state) = prescribed.as_deref_mut() {
            for movement in state.pending.iter() {
                for &destination in &movement.destinations {
                    if !self.get(destination).is_some_and(|block| block.moving()) {
                        return Err(Error::Format(format!(
                            "prescribed move {} lost moving destination at ({}, {}, {})",
                            movement.id, destination.x, destination.y, destination.z
                        )));
                    }
                }
            }
            let due = std::mem::take(state.pending);
            for movement in due {
                for &destination in &movement.destinations {
                    self.finish_moved_block(destination);
                }
                state.settled.push(movement.id);
                if let Some(view) = trace.as_deref_mut() {
                    view.capture(
                        self,
                        StepInfo {
                            title: format!("Tick {tick} | settle prescribed move {}", movement.id),
                            stage: "prescribed",
                            action: Some("settle prescribed move"),
                            tick,
                            active_input: Some(movement.input),
                            prescribed_move_id: Some(movement.id),
                            prescribed_order: Some(order_name(state.order)),
                            movement: Some(MoveOverlay {
                                sources: movement.destinations,
                                ..MoveOverlay::default()
                            }),
                            ..StepInfo::default()
                        },
                    );
                }
            }
        }

        let mut occupied_chunks = BTreeSet::new();
        let mut context = TickContext {
            powered,
            pistons_by_chunk: BTreeMap::new(),
            updates,
        };
        for (pos, block) in self.blocks() {
            occupied_chunks.insert(self.world_chunk(pos));
            if block.kind() == Kind::Piston {
                context.add_piston(self, pos);
            }
        }

        let tick_seed = self.next_random_u64();
        let mut chunks: Vec<Chunk> = occupied_chunks.into_iter().collect();
        let minimum_chunk_x = chunks.iter().map(|chunk| chunk.0).min().unwrap_or(0);
        let minimum_chunk_z = chunks.iter().map(|chunk| chunk.1).min().unwrap_or(0);
        shuffle(&mut chunks, tick_seed);
        let schedule_seed = tick_seed ^ 0xa0761d6478bd642f;
        let mut event_buckets = if prescribed
            .as_deref()
            .is_some_and(|state| state.order == PrescribedOrder::Interleaved)
        {
            let mut buckets = vec![Vec::new(); chunks.len() + 1];
            let mut rng = ShuffleRng(schedule_seed);
            if let Some(state) = prescribed.as_deref() {
                for &intent in state.moves {
                    let bucket = (rng.next() % buckets.len() as u64) as usize;
                    buckets[bucket].push(intent);
                }
            }
            for events in &mut buckets {
                shuffle_with_rng(events, &mut rng);
            }
            Some((buckets, rng))
        } else {
            None
        };
        report.chunks_ticked = chunks.len();
        if prescribed
            .as_deref()
            .is_some_and(|state| state.order == PrescribedOrder::BeforeNatural)
        {
            let state = prescribed.as_deref_mut().unwrap();
            let moves = state.moves.to_vec();
            self.run_prescribed_moves(&moves, &mut context, state, trace.as_deref_mut(), tick)?;
        }
        for (chunk_index, &chunk) in chunks.iter().enumerate() {
            let mut pistons: Vec<Coord> = context
                .pistons_by_chunk
                .get(&chunk)
                .into_iter()
                .flat_map(|positions| positions.iter().copied())
                .filter(|&pos| self.get(pos).is_some_and(|block| !block.moving()))
                .collect();
            // Saving translates all coordinates by a constant whole-chunk
            // offset. Relative chunk positions keep the shuffle unchanged.
            let relative_x = (chunk.0 as i128 - minimum_chunk_x as i128) as u64;
            let relative_z = (chunk.1 as i128 - minimum_chunk_z as i128) as u64;
            let chunk_seed = tick_seed
                ^ relative_x.wrapping_mul(0x517cc1b727220a95)
                ^ relative_z.wrapping_mul(0x6c8e9cf570932bd5);
            shuffle(&mut pistons, chunk_seed);
            if let Some(view) = trace.as_deref_mut() {
                view.capture(
                    self,
                    StepInfo {
                        title: format!("Tick {tick} · chunk ({}, {})", chunk.0, chunk.1),
                        stage: "chunk",
                        tick,
                        chunk_order: chunks.clone(),
                        active_chunk: Some(chunk),
                        ..StepInfo::default()
                    },
                );
            }
            let mut events_by_gap = event_buckets.as_mut().map(|(buckets, rng)| {
                let events = std::mem::take(&mut buckets[chunk_index]);
                let mut gaps = vec![Vec::new(); pistons.len() + 1];
                for event in events {
                    let gap = (rng.next() % gaps.len() as u64) as usize;
                    gaps[gap].push(event);
                }
                gaps
            });
            for piston_index in 0..pistons.len() {
                if let Some(gaps) = events_by_gap.as_mut() {
                    if !gaps[piston_index].is_empty() {
                        let state = prescribed.as_deref_mut().unwrap();
                        self.run_prescribed_moves(
                            &gaps[piston_index],
                            &mut context,
                            state,
                            trace.as_deref_mut(),
                            tick,
                        )?;
                    }
                }
                let pos = pistons[piston_index];
                // An earlier piston in this chunk may have moved this one.
                let Some(block) = self.get(pos) else { continue };
                if block.kind() != Kind::Piston || block.moving() {
                    continue;
                }
                let mut action = "idle";
                let mut movement = None;
                match block.state() {
                    // A failed (angry) piston retries without a new delay.
                    0 if block.starting() || block.angry() => {
                        action = "extend";
                        if trace.is_some() {
                            movement = Some(self.describe_extension(pos, block));
                        }
                        report.extension_attempts += 1;
                        if self.start_extension(pos, block, &mut context, &mut report)? {
                            report.extensions_started += 1;
                        } else {
                            action = "extend failed";
                            report.extension_failures += 1;
                            self.set(
                                pos,
                                Block::piston(block.direction(), block.sticky(), true, 0, false)?,
                            );
                        }
                    }
                    0 if context.powered.contains(&pos) => {
                        action = "start delay";
                        self.set(pos, block.with_starting(true));
                    }
                    1 => {
                        action = "finish extension";
                        let landed = bedrock20.then_some(&mut landed_observers);
                        self.finish_movement(pos, block, 2, landed)?;
                        report.extensions_finished += 1;
                    }
                    2 if !context.powered.contains(&pos) => {
                        action = "retract";
                        if trace.is_some() {
                            movement = Some(self.describe_retraction(pos, block));
                        }
                        self.start_retraction(pos, block, &mut context, &mut report)?;
                        report.retractions_started += 1;
                    }
                    3 => {
                        action = "finish retraction";
                        let landed = bedrock20.then_some(&mut landed_observers);
                        self.finish_movement(pos, block, 0, landed)?;
                        report.retractions_finished += 1;
                    }
                    _ => {}
                }
                if action != "idle" {
                    if let Some(view) = trace.as_deref_mut() {
                        view.capture(
                            self,
                            StepInfo {
                                title: format!(
                                    "Tick {tick} · {action} @ ({}, {}, {})",
                                    pos.x, pos.y, pos.z
                                ),
                                stage: "piston",
                                action: Some(action),
                                tick,
                                chunk_order: chunks.clone(),
                                active_chunk: Some(chunk),
                                active_piston: Some(pos),
                                movement,
                                ..StepInfo::default()
                            },
                        );
                    }
                }
            }
            if let Some(gaps) = events_by_gap.as_mut() {
                if !gaps[pistons.len()].is_empty() {
                    let state = prescribed.as_deref_mut().unwrap();
                    self.run_prescribed_moves(
                        &gaps[pistons.len()],
                        &mut context,
                        state,
                        trace.as_deref_mut(),
                        tick,
                    )?;
                }
            }
        }
        if prescribed
            .as_deref()
            .is_some_and(|state| state.order == PrescribedOrder::AfterNatural)
        {
            let state = prescribed.as_deref_mut().unwrap();
            let moves = state.moves.to_vec();
            self.run_prescribed_moves(&moves, &mut context, state, trace.as_deref_mut(), tick)?;
        }
        if let Some((buckets, _)) = event_buckets.as_mut() {
            let tail = buckets.last_mut().expect("tail event bucket exists");
            if !tail.is_empty() {
                let state = prescribed.as_deref_mut().unwrap();
                self.run_prescribed_moves(tail, &mut context, state, trace.as_deref_mut(), tick)?;
            }
        }
        if let Some(state) = prescribed.as_deref_mut() {
            if state.order == PrescribedOrder::Interleaved {
                state.schedule_seed = Some(schedule_seed);
            }
        }
        context.updates.extend(landed_observers.iter().copied());
        let detection = if bedrock20 {
            Detection::CTick
        } else {
            Detection::Legacy
        };
        if bedrock20 {
            for (pos, block) in self.blocks() {
                if block.kind() != Kind::Piston || block.moving() || block.state() != 0 {
                    continue;
                }
                let front = block.direction() as usize;
                for observer in &landed_observers {
                    let Some(observer_block) = self.get(*observer) else {
                        continue;
                    };
                    let Some(direction) =
                        offset(*observer, DIRECTIONS[observer_block.direction() as usize])
                    else {
                        continue;
                    };
                    if direction == pos
                        || (self.get(direction).is_some_and(is_solid)
                            && DIRECTIONS.iter().enumerate().any(|(index, &side)| {
                                index != front && offset(pos, side) == Some(direction)
                            }))
                    {
                        self.set(pos, block.with_starting(true));
                        break;
                    }
                }
            }
        }
        if self.trigger_observers(&context.updates, detection) {
            if let Some(view) = trace {
                view.capture(
                    self,
                    StepInfo {
                        title: format!("Tick {tick} · observers detect"),
                        stage: "observer",
                        tick,
                        ..StepInfo::default()
                    },
                );
            }
        }
        Ok(report)
    }

    /// Trigger each observer whose watched cell was updated. An observer's
    /// direction is its output side, so it watches the opposite cell.
    ///
    /// Legacy timing powers a stationary observer for the next power stage to
    /// consume. Turning on is not itself an update; a watching observer sees the
    /// pulse when that stage turns it off, one tick later.
    ///
    /// Bedrock20 records a pending detection, also on lit or moving observers,
    /// and lights the observer at the second P-tick after a C-tick change.
    fn trigger_observers(&mut self, updates: &HashSet<Coord>, detection: Detection) -> bool {
        let mut triggered = false;
        for &changed in updates {
            for (index, &direction) in DIRECTIONS.iter().enumerate() {
                let Some(pos) = offset(changed, direction) else {
                    continue;
                };
                let Some(block) = self.get(pos) else { continue };
                let retraction_started = block.held()
                    && offset(pos, DIRECTIONS[block.direction() as usize])
                        .and_then(|piston| self.get(piston))
                        .is_some_and(|piston| piston.kind() == Kind::Piston && piston.state() == 3);
                if block.kind() != Kind::Observer
                    || usize::from(block.direction()) != index
                    || retraction_started
                {
                    continue;
                }
                let next = match detection {
                    Detection::Legacy if block.moving() || block.powered() => continue,
                    Detection::Legacy => block.with_powered(true),
                    Detection::CTick => block.with_queued(true),
                    Detection::PTick => block.with_observer_timing(block.held(), true),
                };
                if next != block {
                    self.set(pos, next);
                    triggered = true;
                }
            }
        }
        triggered
    }

    fn run_prescribed_moves(
        &mut self,
        moves: &[PrescribedMove],
        context: &mut TickContext,
        state: &mut PrescribedTick<'_>,
        mut trace: Option<&mut TickTrace>,
        tick: usize,
    ) -> Result<(), Error> {
        const EAST: (i64, i64, i64) = (1, 0, 0);
        for &intent in moves {
            let id = *state.next_id;
            *state.next_id = state.next_id.wrapping_add(1);
            let mut overlay = MoveOverlay::default();
            let outcome = match self.get(intent.input) {
                None => {
                    overlay.failure = Some((intent.input, "missing prescribed input"));
                    PrescribedOutcome::Failed(PrescribedFailure::MissingInput)
                }
                Some(block) if block.moving() => {
                    overlay.failure = Some((intent.input, "input is already moving"));
                    PrescribedOutcome::Failed(PrescribedFailure::MovingInput)
                }
                Some(_) => match self.discover_move(intent.input, EAST, None, false) {
                    None => {
                        overlay.failure =
                            Some((intent.input, "blocked or simulator push limit exceeded"));
                        PrescribedOutcome::Failed(PrescribedFailure::Blocked)
                    }
                    Some(sources) => {
                        overlay.sources = sources.clone();
                        overlay.destinations = sources
                            .iter()
                            .filter_map(|&pos| offset(pos, EAST))
                            .collect();
                        if sources
                            .iter()
                            .any(|&source| self.has_active_owner_outside(source, &sources))
                        {
                            overlay.failure = sources
                                .iter()
                                .find(|&&source| self.has_active_owner_outside(source, &sources))
                                .copied()
                                .map(|pos| (pos, "source has an active piston owner"));
                            PrescribedOutcome::Failed(PrescribedFailure::OverlapsActiveOwner)
                        } else {
                            let limit = intent.max_load.min(self.push_limit);
                            if sources.len() as u64 > limit {
                                let failing =
                                    sources.get(limit as usize).copied().unwrap_or(intent.input);
                                overlay.failure = Some((failing, "prescribed load limit exceeded"));
                                PrescribedOutcome::Failed(PrescribedFailure::LoadExceeded {
                                    discovered: sources.len(),
                                    limit,
                                })
                            } else {
                                let destinations = self.move_blocks(&sources, EAST, context)?;
                                state.pending.push(PendingPrescribedMove {
                                    id,
                                    input: intent.input,
                                    destinations,
                                });
                                PrescribedOutcome::Moved {
                                    blocks: sources.len(),
                                }
                            }
                        }
                    }
                },
            };
            state.actions.push(PrescribedActionResult {
                id,
                input: intent.input,
                outcome: outcome.clone(),
            });
            if let Some(view) = trace.as_deref_mut() {
                let success = matches!(outcome, PrescribedOutcome::Moved { .. });
                view.capture(
                    self,
                    StepInfo {
                        title: format!(
                            "Tick {tick} | prescribed move {} @ ({}, {}, {})",
                            id, intent.input.x, intent.input.y, intent.input.z
                        ),
                        stage: "prescribed",
                        action: Some(if success {
                            "prescribed move"
                        } else {
                            "prescribed move failed"
                        }),
                        tick,
                        active_input: Some(intent.input),
                        prescribed_move_id: Some(id),
                        prescribed_order: Some(order_name(state.order)),
                        movement: Some(overlay),
                        ..StepInfo::default()
                    },
                );
            }
        }
        Ok(())
    }

    fn has_active_owner_outside(&self, member: Coord, selected: &[Coord]) -> bool {
        self.blocks().into_iter().any(|(owner, block)| {
            block.kind() == Kind::Piston
                && !selected.contains(&owner)
                && self.piston_blocks(owner).contains(&member)
        })
    }

    fn finish_moved_block(&mut self, pos: Coord) {
        if let Some(block) = self.get(pos) {
            let finished = if block.kind() == Kind::Observer {
                block.with_moving(false).with_powered(true)
            } else {
                block.with_moving(false)
            };
            self.set(pos, finished);
        }
    }

    fn describe_extension(&self, pos: Coord, piston: Block) -> MoveOverlay {
        let direction = DIRECTIONS[piston.direction() as usize];
        let Some(first) = offset(pos, direction) else {
            return MoveOverlay {
                failure: Some((pos, "coordinate overflow")),
                ..MoveOverlay::default()
            };
        };
        self.describe_discovery(first, direction, Some(pos), false)
    }

    fn describe_retraction(&self, pos: Coord, piston: Block) -> MoveOverlay {
        let direction = DIRECTIONS[piston.direction() as usize];
        let mut result = MoveOverlay::default();
        if !piston.sticky() {
            return result;
        }
        let Some(first) = offset(pos, direction).and_then(|p| offset(p, direction)) else {
            return result;
        };
        // The arm disappears before pull discovery; it is not an obstruction.
        result = self.describe_discovery(first, opposite(direction), Some(pos), true);
        result
    }

    fn describe_discovery(
        &self,
        first: Coord,
        direction: (i64, i64, i64),
        owner: Option<Coord>,
        pulling: bool,
    ) -> MoveOverlay {
        let mut result = MoveOverlay::default();
        let Some(initial) = self.get(first) else {
            return result;
        };
        if pulling && initial.kind() == Kind::GlazedTerracotta {
            result.failure = Some((first, "glazed terracotta cannot be pulled"));
            return result;
        }
        let mut queue = VecDeque::from([first]);
        let mut selected = BTreeSet::new();
        while let Some(pos) = queue.pop_front() {
            if selected.contains(&pos) {
                continue;
            }
            let Some(block) = self.get(pos) else {
                continue;
            };
            if immovable(pos, block, owner) {
                result.sources = selected.iter().copied().collect();
                result.failure = Some((pos, "immovable obstruction"));
                return result;
            }
            selected.insert(pos);
            if selected.len() as u64 > self.push_limit {
                result.sources = selected.iter().copied().collect();
                result.failure = Some((pos, "push limit exceeded"));
                return result;
            }
            if matches!(block.kind(), Kind::Slime | Kind::Honey) {
                for &side in &DIRECTIONS {
                    let Some(neighbor_pos) = offset(pos, side) else {
                        continue;
                    };
                    let Some(neighbor) = self.get(neighbor_pos) else {
                        continue;
                    };
                    if immovable(neighbor_pos, neighbor, owner) {
                        result.ignored.push(Link {
                            from: pos,
                            to: neighbor_pos,
                            kind: "immovable",
                        });
                    } else if adheres(block.kind(), neighbor.kind()) {
                        result.links.push(Link {
                            from: pos,
                            to: neighbor_pos,
                            kind: "stick",
                        });
                        queue.push_back(neighbor_pos);
                    } else {
                        result.ignored.push(Link {
                            from: pos,
                            to: neighbor_pos,
                            kind: "non-sticking",
                        });
                    }
                }
            }
            let Some(destination) = offset(pos, direction) else {
                result.sources = selected.iter().copied().collect();
                result.failure = Some((pos, "coordinate overflow"));
                return result;
            };
            if self.get(destination).is_some() && !selected.contains(&destination) {
                // The retracting arm is removed before discovery.
                if !(pulling
                    && owner.is_some_and(|owner| {
                        destination == offset(owner, opposite(direction)).unwrap_or(owner)
                    }))
                {
                    result.links.push(Link {
                        from: pos,
                        to: destination,
                        kind: "obstruction",
                    });
                    queue.push_back(destination);
                }
            }
        }
        result.sources = selected.iter().copied().collect();
        result.destinations = result
            .sources
            .iter()
            .filter_map(|&p| offset(p, direction))
            .collect();
        result
    }

    fn power_stage(&mut self, updates: &mut HashSet<Coord>, bedrock20: bool) -> HashSet<Coord> {
        let snapshot = self.blocks();
        let mut hard_powered = HashSet::new();
        for &(pos, block) in &snapshot {
            if block.moving() {
                continue;
            }
            if block.kind() == Kind::Rod || (block.kind() == Kind::Observer && block.powered()) {
                let direction = DIRECTIONS[block.direction() as usize];
                if let Some(target) = offset(pos, direction) {
                    if self.get(target).is_some_and(is_solid) {
                        hard_powered.insert(target);
                    }
                }
            }
        }

        let mut powered = HashSet::new();
        for &(pos, block) in &snapshot {
            if block.kind() != Kind::Piston || block.moving() {
                continue;
            }
            let front = block.direction() as usize;
            for (index, &direction) in DIRECTIONS.iter().enumerate() {
                if index == front {
                    continue;
                }
                let Some(neighbor_pos) = offset(pos, direction) else {
                    continue;
                };
                if hard_powered.contains(&neighbor_pos) {
                    powered.insert(pos);
                    break;
                }
                let Some(neighbor) = self.get(neighbor_pos) else {
                    continue;
                };
                if neighbor.moving() {
                    continue;
                }
                if matches!(neighbor.kind(), Kind::Rod | Kind::RedstoneBlock)
                    || (neighbor.kind() == Kind::Observer
                        && neighbor.powered()
                        && offset(neighbor_pos, DIRECTIONS[neighbor.direction() as usize])
                            == Some(pos))
                {
                    powered.insert(pos);
                    break;
                }
            }
        }

        for (pos, block) in snapshot {
            if block.kind() == Kind::Observer && block.powered() {
                // In bedrock20 a pulse stays lit through this, its first C-tick,
                // and watchers have already seen it turn on.
                let stays_lit = bedrock20 && !block.held() && !block.moving();
                let next = if stays_lit {
                    block.with_observer_timing(true, block.due())
                } else {
                    block.with_powered(false)
                };
                self.set(pos, next);
                if !bedrock20 && !block.moving() {
                    updates.insert(pos);
                }
            }
        }
        powered
    }

    fn is_redstone_powered(&self, target: Coord) -> bool {
        for &direction in &DIRECTIONS {
            let Some(source_pos) = offset(target, direction) else {
                continue;
            };
            let Some(source) = self.get(source_pos) else {
                continue;
            };
            if source.moving() {
                continue;
            }
            if source.kind() == Kind::RedstoneBlock || source.kind() == Kind::Rod {
                return true;
            }
            if source.kind() == Kind::Observer
                && source.powered()
                && offset(source_pos, DIRECTIONS[source.direction() as usize]) == Some(target)
            {
                return true;
            }
        }
        false
    }

    /// Apply one step of gravity, movement and drag to primed TNT. Each axis
    /// (Y, X, Z) is moved on its own and stopped by non-moving blocks.
    fn move_primed_tnt(&self, entity: &mut crate::PrimedTnt) {
        for _ in 0..GAME_TICKS_PER_STEP {
            entity.vy -= TNT_GRAVITY;
            for axis in [1, 0, 2] {
                self.move_tnt_axis(entity, axis);
            }
            entity.vx *= TNT_DRAG;
            entity.vy *= TNT_DRAG;
            entity.vz *= TNT_DRAG;
        }
    }

    fn move_tnt_axis(&self, entity: &mut crate::PrimedTnt, axis: usize) {
        // All coordinates are relative to the current cell.
        let offsets = [entity.x_offset, entity.y_offset, entity.z_offset];
        let below = [TNT_SIZE / 2.0, 0.0, TNT_SIZE / 2.0];
        let above = [TNT_SIZE / 2.0, TNT_SIZE, TNT_SIZE / 2.0];
        let delta = [entity.vx, entity.vy, entity.vz][axis];
        if delta == 0.0 {
            return;
        }
        // Cells the box overlaps on the two other axes.
        let mut span = [(0, 0); 3];
        for other in 0..3 {
            span[other] = (
                (offsets[other] - below[other] + COLLISION_EPSILON).floor() as i64,
                (offsets[other] + above[other] - COLLISION_EPSILON).floor() as i64,
            );
        }
        let solid_layer = |layer: i64| {
            let mut span = span;
            span[axis] = (layer, layer);
            (span[0].0..=span[0].1).any(|x| {
                (span[1].0..=span[1].1).any(|y| {
                    (span[2].0..=span[2].1).any(|z| {
                        offset(entity.position, (x, y, z))
                            .and_then(|pos| self.get(pos))
                            .is_some_and(|block| !block.moving())
                    })
                })
            })
        };
        // Only blocks ahead of the leading face count; overlapping ones are ignored.
        let mut target = offsets[axis] + delta;
        let mut hit = false;
        if delta > 0.0 {
            let face = offsets[axis] + above[axis];
            let mut layer = (face - COLLISION_EPSILON).ceil() as i64;
            while (layer as f64) < face + delta {
                if solid_layer(layer) {
                    target = layer as f64 - above[axis];
                    hit = true;
                    break;
                }
                layer += 1;
            }
        } else {
            let face = offsets[axis] - below[axis];
            let mut layer = (face + COLLISION_EPSILON).floor() as i64 - 1;
            while (layer + 1) as f64 >= face + delta {
                if solid_layer(layer) {
                    target = (layer + 1) as f64 + below[axis];
                    hit = true;
                    break;
                }
                layer -= 1;
            }
        }
        let mut cells = target.floor();
        let mut remainder = target - cells;
        // A tiny negative value can round up to a whole cell.
        if remainder >= 1.0 {
            cells += 1.0;
            remainder = 0.0;
        }
        let (position, stored, velocity) = match axis {
            0 => (&mut entity.position.x, &mut entity.x_offset, &mut entity.vx),
            1 => (&mut entity.position.y, &mut entity.y_offset, &mut entity.vy),
            _ => (&mut entity.position.z, &mut entity.z_offset, &mut entity.vz),
        };
        *position = position.saturating_add(cells as i64);
        *stored = remainder;
        if hit {
            *velocity = 0.0;
        }
    }

    /// Move primed TNT, count down fuses and explode expired TNT one at a time,
    /// in entity order. Returns the destroyed cells.
    fn tick_primed_tnt(
        &mut self,
        report: &mut TickReport,
        updates: &mut HashSet<Coord>,
    ) -> Result<HashSet<Coord>, Error> {
        let mut entities = std::mem::take(&mut self.primed_tnt);
        for entity in &mut entities {
            self.move_primed_tnt(entity);
        }
        // Moving can reorder entities; saved files are always sorted.
        entities.sort_unstable();
        let mut remaining = Vec::with_capacity(entities.len());
        let mut exploding = Vec::new();
        for mut entity in entities {
            if entity.fuse == 1 {
                exploding.push(entity);
            } else {
                entity.fuse -= 1;
                remaining.push(entity);
            }
        }
        self.primed_tnt = remaining;
        report.tnt_detonations += exploding.len();

        // Derived from the saved state without advancing it.
        let mut seeds = ShuffleRng(self.rng_state ^ EXPLOSION_SEED_SALT);
        let mut destroyed = HashSet::new();
        for entity in exploding {
            let centre = [
                entity.x_offset,
                entity.y_offset + BLAST_HEIGHT,
                entity.z_offset,
            ];
            let crater = self.blast_crater(entity.position, centre, ShuffleRng(seeds.next()));
            self.destroy_blocks(crater, &mut destroyed)?;
        }
        updates.extend(destroyed.iter().copied());
        Ok(destroyed)
    }

    /// Cast every ray against the unmodified world and collect the blocks hit
    /// with strength to spare.
    fn blast_crater(&self, cell: Coord, centre: [f64; 3], mut rng: ShuffleRng) -> BTreeSet<Coord> {
        let mut crater = BTreeSet::new();
        for x in 0..16 {
            for y in 0..16 {
                for z in 0..16 {
                    if ![x, y, z].iter().any(|&v| v == 0 || v == 15) {
                        continue;
                    }
                    let ray = [x, y, z].map(|v| f64::from(v) / 15.0 * 2.0 - 1.0);
                    let length = ray.iter().map(|v| v * v).sum::<f64>().sqrt();
                    let step = ray.map(|v| v / length * RAY_STEP);
                    let random = (rng.next() >> 11) as f64 / (1u64 << 53) as f64;
                    let mut strength = TNT_POWER * (0.7 + 0.6 * random);
                    // Relative to the TNT's cell, so craters survive translation.
                    let mut point = centre;
                    while strength > 0.0 {
                        let step_offset = (
                            point[0].floor() as i64,
                            point[1].floor() as i64,
                            point[2].floor() as i64,
                        );
                        let Some(pos) = offset(cell, step_offset) else {
                            break;
                        };
                        if let Some(block) = self.get(pos) {
                            strength -= (blast_resistance(block) + 0.3) * 0.3;
                            if strength > 0.0 {
                                crater.insert(pos);
                            }
                        }
                        for (value, delta) in point.iter_mut().zip(step) {
                            *value += delta;
                        }
                        strength -= RAY_DECAY;
                    }
                }
            }
        }
        crater
    }

    /// Remove a crater, taking the other half of any extended piston with it
    /// and releasing blocks that a destroyed piston was moving.
    fn destroy_blocks(
        &mut self,
        mut crater: BTreeSet<Coord>,
        destroyed: &mut HashSet<Coord>,
    ) -> Result<(), Error> {
        let extended_front = |flyer: &Flyer, pos: Coord| {
            let block = flyer
                .get(pos)
                .filter(|block| block.kind() == Kind::Piston && matches!(block.state(), 1 | 2))?;
            offset(pos, DIRECTIONS[block.direction() as usize]).filter(|&front| {
                flyer
                    .get(front)
                    .is_some_and(|arm| arm.kind() == Kind::PistonArm)
            })
        };
        for pos in crater.clone() {
            if let Some(arm) = extended_front(self, pos) {
                crater.insert(arm);
            }
            if self.get(pos).map(Block::kind) == Some(Kind::PistonArm) {
                for &direction in &DIRECTIONS {
                    if let Some(base) = offset(pos, opposite(direction)) {
                        if extended_front(self, base) == Some(pos) {
                            crater.insert(base);
                        }
                    }
                }
            }
        }

        let mut released = BTreeSet::new();
        for &pos in &crater {
            released.extend(self.piston_blocks(pos).iter().copied());
        }
        for &pos in &crater {
            self.remove(pos);
            destroyed.insert(pos);
        }
        for list in self.piston_blocks.values_mut() {
            list.retain(|member| !crater.contains(member));
        }
        self.piston_blocks.retain(|_, list| !list.is_empty());
        for member in released {
            let still_owned = self
                .piston_blocks
                .values()
                .any(|list| list.contains(&member));
            if !still_owned && self.get(member).is_some_and(|block| block.moving()) {
                self.finish_moved_block(member);
            }
        }
        Ok(())
    }

    fn tick_containers(
        &mut self,
        report: &mut TickReport,
        updates: &mut HashSet<Coord>,
    ) -> Result<(), Error> {
        let blocks = self.blocks();
        let mut processed_hoppers = HashSet::new();
        let mut dispensed = Vec::new();

        for &(pos, block) in &blocks {
            if block.kind() != Kind::Dispenser || block.moving() {
                continue;
            }
            let mut state = self.container_state(pos);
            let powered = self.is_redstone_powered(pos);
            // An empty dispenser still activates.
            if powered && !state.powered {
                updates.insert(pos);
            }
            if powered && !state.powered && state.tnt_count > 0 {
                state.tnt_count -= 1;
                let spawn = offset(pos, DIRECTIONS[block.direction() as usize])
                    .ok_or_else(|| Error::Format("dispenser position overflow".into()))?;
                dispensed.push((pos, spawn));
                report.tnt_dispensed += 1;
            }
            state.powered = powered;
            self.set_container_state(pos, state)?;
        }

        // Block iteration order changes when saving shifts Y; coordinate order
        // does not, so each dispenser keeps its angle.
        dispensed.sort_unstable();
        let mut angles = ShuffleRng(self.rng_state ^ LAUNCH_SEED_SALT);
        for (_, spawn) in dispensed {
            let random = (angles.next() >> 11) as f64 / (1u64 << 53) as f64;
            let (sin, cos) = (random * std::f64::consts::TAU).sin_cos();
            let mut entity = crate::PrimedTnt::new(spawn, crate::TNT_FUSE_TICKS);
            entity.vx = -sin * TNT_LAUNCH_SPEED;
            entity.vy = TNT_LAUNCH_VY;
            entity.vz = -cos * TNT_LAUNCH_SPEED;
            self.add_primed_tnt(entity)?;
        }

        for &(pos, block) in &blocks {
            if block.kind() != Kind::Hopper || block.moving() {
                continue;
            }
            let mut state = self.container_state(pos);
            if state.cooldown > 1 {
                state.cooldown -= 1;
                self.set_container_state(pos, state)?;
                continue;
            }
            if state.cooldown == 1 {
                state.cooldown = 0;
                self.set_container_state(pos, state)?;
            }
            if self.is_redstone_powered(pos) || processed_hoppers.contains(&pos) {
                continue;
            }

            let output = offset(pos, DIRECTIONS[block.direction() as usize]);
            let input = offset(pos, DIRECTIONS[2]);
            let transfer = output
                .filter(|&target| target != pos)
                .filter(|&target| {
                    self.get(target).is_some_and(|candidate| {
                        matches!(
                            candidate.kind(),
                            Kind::Hopper | Kind::Chest | Kind::Dispenser
                        ) && !candidate.moving()
                    })
                })
                .filter(|&target| {
                    state.tnt_count > 0
                        && self.container_state(target).tnt_count
                            < crate::container_capacity(self.get(target).unwrap().kind())
                })
                .map(|target| (pos, target))
                .or_else(|| {
                    input
                        .filter(|&source| source != pos)
                        .filter(|&source| {
                            self.get(source).is_some_and(|candidate| {
                                matches!(
                                    candidate.kind(),
                                    Kind::Hopper | Kind::Chest | Kind::Dispenser
                                ) && !candidate.moving()
                            })
                        })
                        .filter(|&source| {
                            self.container_state(source).tnt_count > 0
                                && state.tnt_count < crate::container_capacity(Kind::Hopper)
                        })
                        .map(|source| (source, pos))
                });

            if let Some((source, target)) = transfer {
                let mut source_state = self.container_state(source);
                let mut target_state = self.container_state(target);
                source_state.tnt_count -= 1;
                target_state.tnt_count += 1;
                if source == pos {
                    source_state.cooldown = 8;
                } else {
                    state.cooldown = 8;
                    target_state.cooldown = 8;
                }
                self.set_container_state(source, source_state)?;
                self.set_container_state(target, target_state)?;
                processed_hoppers.insert(source);
                processed_hoppers.insert(target);
                report.hopper_transfers += 1;
            }
        }
        Ok(())
    }

    /// Fixed-point closure over forward obstructions and six-face slime/honey
    /// adhesion. Immovable neighbors are not adhesive; immovable obstructions
    /// block the attempt. Glazed terracotta may be pushed by an obstruction,
    /// but cannot be directly pulled or added through adhesion.
    fn discover_move(
        &self,
        first: Coord,
        direction: (i64, i64, i64),
        owner: Option<Coord>,
        pulling: bool,
    ) -> Option<Vec<Coord>> {
        let first_block = match self.get(first) {
            Some(block) => block,
            None => return Some(Vec::new()),
        };
        if pulling && first_block.kind() == Kind::GlazedTerracotta {
            return None;
        }
        let mut queue = VecDeque::from([first]);
        let mut selected = BTreeSet::new();
        while let Some(pos) = queue.pop_front() {
            if selected.contains(&pos) {
                continue;
            }
            let block = self.get(pos)?;
            if immovable(pos, block, owner) {
                return None;
            }
            selected.insert(pos);
            if selected.len() as u64 > self.push_limit {
                return None;
            }

            if matches!(block.kind(), Kind::Slime | Kind::Honey) {
                for &neighbor_direction in &DIRECTIONS {
                    let Some(neighbor_pos) = offset(pos, neighbor_direction) else {
                        continue;
                    };
                    let Some(neighbor) = self.get(neighbor_pos) else {
                        continue;
                    };
                    if !immovable(neighbor_pos, neighbor, owner)
                        && adheres(block.kind(), neighbor.kind())
                    {
                        queue.push_back(neighbor_pos);
                    }
                }
            }

            let destination = offset(pos, direction)?;
            if self.get(destination).is_some() && !selected.contains(&destination) {
                queue.push_back(destination);
            }
        }
        Some(selected.into_iter().collect())
    }

    fn remove_indexed(&mut self, pos: Coord, context: &mut TickContext) -> Option<Block> {
        let old = self.remove(pos);
        if old.is_some() {
            context.updates.insert(pos);
        }
        if old.is_some_and(|block| block.kind() == Kind::Piston) {
            context.remove_piston(self, pos);
        }
        context.powered.remove(&pos);
        old
    }

    fn place_indexed(&mut self, pos: Coord, block: Block, context: &mut TickContext) {
        let old = self.set(pos, block);
        context.updates.insert(pos);
        if old.is_some_and(|previous| previous.kind() == Kind::Piston) {
            context.remove_piston(self, pos);
        }
        if block.kind() == Kind::Piston {
            context.add_piston(self, pos);
        }
        context.powered.remove(&pos);
    }

    fn move_blocks(
        &mut self,
        sources: &[Coord],
        direction: (i64, i64, i64),
        context: &mut TickContext,
    ) -> Result<Vec<Coord>, Error> {
        let selected: HashSet<Coord> = sources.iter().copied().collect();
        let mut entries = Vec::with_capacity(sources.len());
        for &source in sources {
            let destination = offset(source, direction).expect("discovery checked destinations");
            let block = self.get(source).expect("discovery selected occupied block");
            let piston_list = self.piston_blocks(source).to_vec();
            let container_state = self.container_state(source);
            entries.push((source, destination, block, piston_list, container_state));
        }
        for &(source, _, _, _, _) in &entries {
            self.remove_indexed(source, context);
        }
        let mut destinations = Vec::with_capacity(entries.len());
        for &(_, destination, block, _, _) in &entries {
            let moving = if block.kind() == Kind::Observer {
                block.with_powered(false).with_moving(true)
            } else {
                block.with_moving(true)
            };
            self.place_indexed(destination, moving, context);
            destinations.push(destination);
        }
        for &(_, destination, block, ref list, container_state) in &entries {
            if container_state != crate::ContainerState::default() {
                self.set_container_state(destination, container_state)?;
            }
            if block.kind() == Kind::Piston && !list.is_empty() {
                let translated = list
                    .iter()
                    .map(|&member| {
                        if selected.contains(&member) {
                            offset(member, direction).expect("discovery checked destinations")
                        } else {
                            member
                        }
                    })
                    .collect();
                self.set_piston_blocks(destination, translated)?;
            }
        }
        Ok(destinations)
    }

    fn start_extension(
        &mut self,
        pos: Coord,
        piston: Block,
        context: &mut TickContext,
        report: &mut TickReport,
    ) -> Result<bool, Error> {
        let direction = DIRECTIONS[piston.direction() as usize];
        let Some(front) = offset(pos, direction) else {
            return Ok(false);
        };
        let Some(sources) = self.discover_move(front, direction, Some(pos), false) else {
            return Ok(false);
        };
        let destinations = self.move_blocks(&sources, direction, context)?;
        report.blocks_moved += destinations.len();
        self.place_indexed(front, Block::plain(Kind::PistonArm, false)?, context);
        self.set(
            pos,
            Block::piston(piston.direction(), piston.sticky(), false, 1, false)?,
        );
        context.updates.insert(pos);
        self.set_piston_blocks(pos, destinations)?;
        Ok(true)
    }

    fn start_retraction(
        &mut self,
        pos: Coord,
        piston: Block,
        context: &mut TickContext,
        report: &mut TickReport,
    ) -> Result<(), Error> {
        let direction = DIRECTIONS[piston.direction() as usize];
        if let Some(front) = offset(pos, direction) {
            self.remove_indexed(front, context);
        }
        let mut destinations = Vec::new();
        if piston.sticky() {
            if let Some(first) = offset(pos, direction).and_then(|p| offset(p, direction)) {
                if let Some(sources) =
                    self.discover_move(first, opposite(direction), Some(pos), true)
                {
                    destinations = self.move_blocks(&sources, opposite(direction), context)?;
                    report.blocks_moved += destinations.len();
                }
            }
        }
        self.set(
            pos,
            Block::piston(
                piston.direction(),
                piston.sticky(),
                piston.angry(),
                3,
                false,
            )?,
        );
        context.updates.insert(pos);
        self.set_piston_blocks(pos, destinations)?;
        Ok(())
    }

    /// `landed` collects observers turning on as they land (bedrock20 only).
    fn finish_movement(
        &mut self,
        pos: Coord,
        piston: Block,
        next_state: u8,
        mut landed: Option<&mut HashSet<Coord>>,
    ) -> Result<(), Error> {
        let destinations = self.piston_blocks(pos).to_vec();
        for destination in destinations {
            self.finish_moved_block(destination);
            if let Some(updates) = landed.as_deref_mut() {
                if self.get(destination).is_some_and(Block::powered) {
                    updates.insert(destination);
                }
            }
        }
        self.set_piston_blocks(pos, Vec::new())?;
        self.set(
            pos,
            Block::piston(
                piston.direction(),
                piston.sticky(),
                piston.angry(),
                next_state,
                false,
            )?,
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piston(direction: u8, sticky: bool, angry: bool, state: u8, moving: bool) -> Block {
        Block::piston(direction, sticky, angry, state, moving).unwrap()
    }

    fn pending_piston(direction: u8) -> Block {
        piston(direction, false, false, 0, false).with_starting(true)
    }

    fn plain(kind: Kind) -> Block {
        Block::plain(kind, false).unwrap()
    }

    fn powered_piston(sticky: bool) -> Flyer {
        let mut flyer = Flyer::with_defaults();
        flyer.set(Coord::new(0, 0, 0), piston(0, sticky, false, 0, false));
        flyer.set(Coord::new(0, -1, 0), Block::rod(0, false).unwrap());
        flyer
    }

    fn six_block_flyer() -> Flyer {
        let mut flyer = Flyer::new(0, 0, 2, 12).unwrap();
        flyer.set(Coord::new(0, 0, 0), piston(0, false, false, 0, false));
        flyer.set(Coord::new(1, 0, 1), piston(1, true, false, 0, false));
        flyer.set(Coord::new(0, 0, 1), plain(Kind::Slime));
        flyer.set(Coord::new(1, 0, 0), plain(Kind::Slime));
        flyer.set(
            Coord::new(0, 1, 1),
            Block::observer(3, true, false).unwrap(),
        );
        flyer.set(
            Coord::new(1, 1, 0),
            Block::observer(3, false, false).unwrap(),
        );
        flyer
    }

    /// Bytes recorded before bedrock20 was added.
    #[test]
    fn legacy_timing_is_unchanged() {
        let mut flyer = six_block_flyer();
        for _ in 0..101 {
            flyer.tick().unwrap();
        }
        let hex: String = flyer
            .to_bytes()
            .unwrap()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            hex,
            "46464c59020000004bf462382f06e36b0c01000000070c0009000e0001001c0001001d000a001e00\
             29050e0167001c016700000000"
        );
    }

    fn lit(flyer: &Flyer, pos: Coord) -> bool {
        flyer.get(pos).unwrap().powered()
    }

    #[test]
    fn bedrock20_observer_turns_on_at_the_next_p_tick_after_detection() {
        let mut flyer = Flyer::new(0, 0, 1, 12).unwrap();
        let first = Coord::new(0, 0, 0);
        let second = Coord::new(1, 0, 0);
        flyer.set(Coord::new(-1, 0, 0), piston(2, false, false, 0, false));
        flyer.set(Coord::new(-1, -1, 0), plain(Kind::RedstoneBlock));
        flyer.set(first, Block::observer(0, false, false).unwrap());
        flyer.set(second, Block::observer(0, false, false).unwrap());
        let mut seen = (Vec::new(), Vec::new());
        for gt in 1..=12 {
            flyer.tick_bedrock20(gt).unwrap();
            if lit(&flyer, first) {
                seen.0.push(gt);
            }
            if lit(&flyer, second) {
                seen.1.push(gt);
            }
        }
        // The piston starts extending at GT 4.
        assert_eq!(seen, (vec![7, 8], vec![9, 10]));
    }

    #[test]
    fn bedrock20_keeps_changes_detected_while_pending_or_lit() {
        let mut flyer = Flyer::new(0, 0, 1, 12).unwrap();
        let pos = Coord::new(0, 0, 0);
        flyer.set(pos, Block::observer(0, false, false).unwrap());
        let updates = HashSet::from([Coord::new(-1, 0, 0)]);
        let mut seen = Vec::new();
        for gt in 1..=12 {
            flyer.tick_bedrock20(gt).unwrap();
            // While pending at GT 4 and while lit at GT 8.
            if [2, 4, 8].contains(&gt) {
                flyer.trigger_observers(&updates, Detection::CTick);
            }
            if lit(&flyer, pos) {
                seen.push(gt);
            }
        }
        assert_eq!(seen, [5, 6, 7, 8, 11, 12]);
    }

    #[test]
    fn bedrock20_pending_detection_survives_saving_and_moving() {
        let mut flyer = Flyer::new(0, 0, 1, 12).unwrap();
        flyer.set(Coord::new(0, 0, 0), pending_piston(0));
        flyer.set(Coord::new(1, 0, 0), plain(Kind::Slime));
        flyer.set(
            Coord::new(1, 1, 0),
            Block::observer(2, false, false).unwrap().with_queued(true),
        );
        let mut seen = Vec::new();
        for gt in 2..=8 {
            flyer.tick_bedrock20(gt).unwrap();
            flyer = Flyer::from_bytes(&flyer.to_bytes().unwrap()).unwrap();
            let (_, observer) = flyer
                .blocks()
                .into_iter()
                .find(|(_, block)| block.kind() == Kind::Observer)
                .unwrap();
            seen.push((observer.moving(), observer.powered(), observer.pending()));
        }
        // Due at GT 5 while moving, so it waits; landing lights it at GT 4.
        assert_eq!(
            seen,
            [
                (true, false, true),
                (true, false, true),
                (false, true, true),
                (false, true, false),
                (false, true, false),
                (false, false, false),
                (false, false, false),
            ]
        );
    }

    #[test]
    fn bedrock20_held_observer_ignores_signal_after_retraction_starts() {
        let observer = Coord::new(0, 0, 0);
        let piston_pos = Coord::new(1, 0, 0);
        let watched = Coord::new(-1, 0, 0);
        let mut flyer = Flyer::new(0, 0, 1, 12).unwrap();
        flyer.set(
            observer,
            Block::observer(0, true, false)
                .unwrap()
                .with_observer_timing(true, false),
        );
        flyer.set(piston_pos, piston(0, false, false, 3, false));
        let updates = HashSet::from([watched]);

        assert!(!flyer.trigger_observers(&updates, Detection::CTick));
        assert!(!flyer.get(observer).unwrap().pending());

        flyer.set(piston_pos, piston(0, false, false, 2, false));
        assert!(flyer.trigger_observers(&updates, Detection::CTick));
        assert!(flyer.get(observer).unwrap().pending());
    }

    #[test]
    fn bedrock20_moved_observer_outputs_immediately() {
        let mut flyer = Flyer::new(0, 0, 1, 12).unwrap();
        flyer.set(Coord::new(0, 0, 0), piston(0, false, false, 0, false));
        flyer.set(Coord::new(-1, 0, 0), plain(Kind::RedstoneBlock));
        flyer.set(
            Coord::new(1, 0, 0),
            Block::observer(2, false, false).unwrap(),
        );
        let moved = Coord::new(2, 0, 0);
        let mut states = Vec::new();
        for gt in 1..=6 {
            flyer.tick_bedrock20(gt).unwrap();
            states.push((
                flyer.get(Coord::new(0, 0, 0)).unwrap().state(),
                flyer.get(moved).is_some_and(Block::powered),
            ));
        }
        // Start at GT 2, move from GT 4, land lit at GT 6.
        assert_eq!(
            states,
            [
                (0, false),
                (0, false),
                (0, false),
                (1, false),
                (1, false),
                (2, true)
            ]
        );
    }

    #[test]
    fn bedrock20_matches_legacy_without_observer_detections() {
        let mut machines = vec![powered_piston(true)];
        let mut redstone = Flyer::new(0, 0, 7, 12).unwrap();
        redstone.set(Coord::new(0, 0, 0), Block::dispenser(0, false).unwrap());
        redstone.set(
            Coord::new(0, 1, 0),
            Block::observer(3, true, false).unwrap(),
        );
        redstone.set(Coord::new(0, 2, 0), Block::hopper(3, false).unwrap());
        redstone
            .set_container_state(
                Coord::new(0, 2, 0),
                crate::ContainerState {
                    tnt_count: 3,
                    ..Default::default()
                },
            )
            .unwrap();
        machines.push(redstone);
        for machine in machines {
            // Loading normalizes coordinates, so load both.
            let bytes = machine.to_bytes().unwrap();
            let mut legacy = Flyer::from_bytes(&bytes).unwrap();
            let mut bedrock = Flyer::from_bytes(&bytes).unwrap();
            for step in 1..=60 {
                legacy.tick().unwrap();
                bedrock.tick_bedrock20(2 * step - 1).unwrap();
                bedrock.tick_bedrock20(2 * step).unwrap();
                assert_eq!(legacy.blocks(), bedrock.blocks(), "step {step}");
                assert_eq!(legacy.rng_state, bedrock.rng_state);
                assert_eq!(legacy.container_states(), bedrock.container_states());
                assert_eq!(legacy.primed_tnt(), bedrock.primed_tnt());
                // Round-trip as the viewer does between ticks.
                bedrock = Flyer::from_bytes(&bedrock.to_bytes().unwrap()).unwrap();
            }
        }
    }

    #[test]
    fn bedrock20_two_way_flyer_keeps_both_sides_cycling() {
        let hex = "46464c590200000001000000000000000c010000001000000700010001000200\
                   0900010101000201470001020100020209010302020001030100020329010303\
                   02000204670103040200020529000305020004052700000000";
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let mut flyer = Flyer::from_bytes(&bytes).unwrap();
        // Blocks move only along x, so height identifies each one.
        let at = |flyer: &Flyer, y: i64, kind: Kind| {
            flyer
                .blocks()
                .into_iter()
                .find(|(pos, block)| pos.y == y && block.kind() == kind)
                .unwrap()
        };
        let pistons = [0, 2, 3, 5];
        let mut states = [0; 4];
        let mut retractions = [(); 4].map(|_| Vec::new());
        let mut x_at_100 = [0; 4];
        for gt in 1..=200 {
            flyer.tick_bedrock20(gt).unwrap();
            for (i, &y) in pistons.iter().enumerate() {
                let (pos, block) = at(&flyer, y, Kind::Piston);
                if block.state() == 3 && states[i] != 3 {
                    retractions[i].push(gt);
                }
                states[i] = block.state();
                if gt == 100 {
                    x_at_100[i] = pos.x;
                }
            }
            if gt == 15 {
                assert!(at(&flyer, 1, Kind::Observer).1.powered());
            }
        }
        assert_eq!(retractions[0].first(), Some(&16));
        assert_eq!(retractions[1].first(), Some(&18));
        for (i, &y) in pistons.iter().enumerate() {
            assert!(*retractions[i].last().unwrap() > 170, "y={y} stopped");
            assert!(at(&flyer, y, Kind::Piston).0.x > x_at_100[i], "y={y} stuck");
        }
    }

    #[test]
    fn observer_timing_is_saved_as_version_6() {
        let mut flyer = Flyer::new(0, 0, 1, 12).unwrap();
        let pos = Coord::new(0, 0, 0);
        flyer.set(
            pos,
            Block::observer(0, true, false)
                .unwrap()
                .with_observer_timing(true, true),
        );
        let bytes = flyer.to_bytes().unwrap();
        assert_eq!(bytes[4], 6);
        let mut loaded = Flyer::from_bytes(&bytes).unwrap();
        assert_eq!(loaded.blocks(), flyer.blocks());
        // Legacy timing consumes a pending detection as an ordinary pulse.
        loaded.tick().unwrap();
        assert!(!loaded.get(pos).unwrap().powered());
        assert_eq!(loaded.to_bytes().unwrap()[4], 2);
    }

    #[test]
    fn one_tick_pulse_timeline() {
        const PISTON: Coord = Coord { x: 0, y: 0, z: 0 };
        let mut flyer = Flyer::with_defaults();
        flyer.set(PISTON, piston(0, false, false, 0, false));
        flyer.set(
            Coord::new(-1, 0, 0),
            Block::observer(0, true, false).unwrap(),
        );
        // (state, pending start, immovable): delay, extending, extended,
        // retracting, retracted.
        for expected in [
            (0, true, false),
            (1, false, true),
            (2, false, true),
            (3, false, true),
            (0, false, false),
        ] {
            flyer.tick().unwrap();
            let block = flyer.get(PISTON).unwrap();
            let actual = (
                block.state(),
                block.starting(),
                immovable(PISTON, block, None),
            );
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn piston_that_stays_powered_stays_extended() {
        let mut flyer = powered_piston(true);
        let states: Vec<u8> = (0..6)
            .map(|_| {
                flyer.tick().unwrap();
                flyer.get(Coord::new(0, 0, 0)).unwrap().state()
            })
            .collect();
        assert_eq!(states, [0, 1, 2, 2, 2, 2]);
    }

    #[test]
    fn extend_finish_retract_finish() {
        let mut flyer = powered_piston(true);
        flyer.set(Coord::new(1, 0, 0), plain(Kind::Slime));
        flyer.tick().unwrap(); // start delay
        let first = flyer.tick().unwrap();
        assert_eq!(first.extensions_started, 1);
        assert_eq!(flyer.get(Coord::new(0, 0, 0)).unwrap().state(), 1);
        assert_eq!(
            flyer.get(Coord::new(1, 0, 0)).unwrap().kind(),
            Kind::PistonArm
        );
        assert!(flyer.get(Coord::new(2, 0, 0)).unwrap().moving());
        assert_eq!(
            flyer.piston_blocks(Coord::new(0, 0, 0)),
            &[Coord::new(2, 0, 0)]
        );

        flyer.tick().unwrap();
        assert_eq!(flyer.get(Coord::new(0, 0, 0)).unwrap().state(), 2);
        assert!(!flyer.get(Coord::new(2, 0, 0)).unwrap().moving());
        assert!(flyer.piston_blocks(Coord::new(0, 0, 0)).is_empty());

        flyer.remove(Coord::new(0, -1, 0));
        flyer.tick().unwrap();
        assert_eq!(flyer.get(Coord::new(0, 0, 0)).unwrap().state(), 3);
        assert!(flyer.get(Coord::new(1, 0, 0)).unwrap().moving());
        assert!(flyer.get(Coord::new(2, 0, 0)).is_none());
        assert_eq!(
            flyer.piston_blocks(Coord::new(0, 0, 0)),
            &[Coord::new(1, 0, 0)]
        );

        flyer.tick().unwrap();
        assert_eq!(flyer.get(Coord::new(0, 0, 0)).unwrap().state(), 0);
        assert!(!flyer.get(Coord::new(1, 0, 0)).unwrap().moving());
        assert!(flyer.piston_blocks(Coord::new(0, 0, 0)).is_empty());
    }

    #[test]
    fn sticky_closure_ignores_immovable_and_incompatible_neighbors() {
        let mut flyer = powered_piston(false);
        flyer.set(Coord::new(1, 0, 0), plain(Kind::Slime));
        flyer.set(Coord::new(1, 1, 0), plain(Kind::SmoothStone));
        flyer.set(Coord::new(1, 0, 1), plain(Kind::Honey));
        flyer.set(Coord::new(1, 0, -1), plain(Kind::GlazedTerracotta));
        flyer.set(Coord::new(1, -1, 0), plain(Kind::PistonArm));
        flyer.tick().unwrap(); // start delay
        flyer.tick().unwrap();
        assert_eq!(flyer.get(Coord::new(2, 0, 0)).unwrap().kind(), Kind::Slime);
        assert_eq!(
            flyer.get(Coord::new(2, 1, 0)).unwrap().kind(),
            Kind::SmoothStone
        );
        assert_eq!(flyer.get(Coord::new(1, 0, 1)).unwrap().kind(), Kind::Honey);
        assert_eq!(
            flyer.get(Coord::new(1, 0, -1)).unwrap().kind(),
            Kind::GlazedTerracotta
        );
        assert_eq!(
            flyer.get(Coord::new(1, -1, 0)).unwrap().kind(),
            Kind::PistonArm
        );
        assert_eq!(flyer.piston_blocks(Coord::new(0, 0, 0)).len(), 2);
    }

    #[test]
    fn collision_with_immovable_fails_but_touching_it_does_not() {
        let mut flyer = powered_piston(false);
        flyer.set(Coord::new(1, 0, 0), plain(Kind::Slime));
        flyer.set(Coord::new(2, 0, 0), plain(Kind::PistonArm));
        flyer.tick().unwrap(); // start delay
        let report = flyer.tick().unwrap();
        assert_eq!(report.extension_failures, 1);
        assert_eq!(flyer.get(Coord::new(1, 0, 0)).unwrap().kind(), Kind::Slime);
        let block = flyer.get(Coord::new(0, 0, 0)).unwrap();
        assert_eq!(block.state(), 0);
        assert!(block.angry());
    }

    #[test]
    fn push_limit_counts_the_entire_discovered_set() {
        let mut flyer = Flyer::new(0, 0, 0, 1).unwrap();
        flyer.set(Coord::new(0, 0, 0), piston(0, false, false, 0, false));
        flyer.set(Coord::new(0, -1, 0), Block::rod(0, false).unwrap());
        flyer.set(Coord::new(1, 0, 0), plain(Kind::SmoothStone));
        flyer.set(Coord::new(2, 0, 0), plain(Kind::Glass));
        flyer.tick().unwrap(); // start delay
        assert_eq!(flyer.tick().unwrap().extension_failures, 1);
        assert_eq!(
            flyer.get(Coord::new(1, 0, 0)).unwrap().kind(),
            Kind::SmoothStone
        );
        assert_eq!(flyer.get(Coord::new(2, 0, 0)).unwrap().kind(), Kind::Glass);
    }

    #[test]
    fn moving_ordinary_block_does_not_collect_stationary_slime() {
        let mut flyer = powered_piston(false);
        flyer.set(Coord::new(1, 0, 0), plain(Kind::SmoothStone));
        flyer.set(Coord::new(1, 0, 1), plain(Kind::Slime));
        flyer.tick().unwrap(); // start delay
        flyer.tick().unwrap();
        assert_eq!(
            flyer.get(Coord::new(2, 0, 0)).unwrap().kind(),
            Kind::SmoothStone
        );
        assert_eq!(flyer.get(Coord::new(1, 0, 1)).unwrap().kind(), Kind::Slime);
        assert_eq!(flyer.piston_blocks(Coord::new(0, 0, 0)).len(), 1);
    }

    #[test]
    fn power_is_directional_and_moving_sources_are_inert() {
        let mut flyer = Flyer::with_defaults();
        flyer.set(Coord::new(0, 0, 0), piston(0, false, false, 0, false));
        flyer.set(Coord::new(1, 0, 0), plain(Kind::RedstoneBlock));
        flyer.tick().unwrap();
        assert!(!flyer.get(Coord::new(0, 0, 0)).unwrap().starting());

        flyer.set(Coord::new(0, 1, 0), plain(Kind::SmoothStone));
        flyer.set(
            Coord::new(0, 2, 0),
            Block::observer(3, true, false).unwrap(),
        );
        flyer.tick().unwrap();
        assert!(!flyer.get(Coord::new(0, 2, 0)).unwrap().powered());
        flyer.tick().unwrap();
        assert_eq!(flyer.get(Coord::new(0, 0, 0)).unwrap().state(), 1);

        let mut moving_source = Flyer::with_defaults();
        moving_source.set(Coord::new(0, 0, 0), piston(0, false, false, 0, false));
        moving_source.set(
            Coord::new(0, 1, 0),
            Block::plain(Kind::RedstoneBlock, true).unwrap(),
        );
        moving_source.tick().unwrap();
        assert!(!moving_source.get(Coord::new(0, 0, 0)).unwrap().starting());
    }

    #[test]
    fn glazed_can_be_pushed_but_not_pulled() {
        let mut flyer = powered_piston(true);
        flyer.set(Coord::new(1, 0, 0), plain(Kind::GlazedTerracotta));
        flyer.tick().unwrap(); // start delay
        flyer.tick().unwrap();
        flyer.tick().unwrap();
        flyer.remove(Coord::new(0, -1, 0));
        flyer.tick().unwrap();
        assert_eq!(
            flyer.get(Coord::new(2, 0, 0)).unwrap().kind(),
            Kind::GlazedTerracotta
        );
        assert!(flyer.get(Coord::new(1, 0, 0)).is_none());
        assert!(flyer.piston_blocks(Coord::new(0, 0, 0)).is_empty());
    }

    #[test]
    fn sticky_pull_can_push_an_obstruction_backward() {
        let mut flyer = Flyer::with_defaults();
        let owner = Coord::new(0, 0, 0);
        flyer.set(owner, piston(0, true, false, 2, false));
        flyer.set(Coord::new(1, 0, 0), plain(Kind::PistonArm));
        flyer.set(Coord::new(2, 0, 0), plain(Kind::Slime));
        flyer.set(Coord::new(2, 0, 1), plain(Kind::SmoothStone));
        flyer.set(Coord::new(1, 0, 1), plain(Kind::GlazedTerracotta));
        flyer.tick().unwrap();
        assert_eq!(flyer.get(owner).unwrap().state(), 3);
        assert_eq!(flyer.get(Coord::new(1, 0, 0)).unwrap().kind(), Kind::Slime);
        assert_eq!(
            flyer.get(Coord::new(1, 0, 1)).unwrap().kind(),
            Kind::SmoothStone
        );
        assert_eq!(
            flyer.get(Coord::new(0, 0, 1)).unwrap().kind(),
            Kind::GlazedTerracotta
        );
        assert_eq!(flyer.piston_blocks(owner).len(), 3);
    }

    #[test]
    fn phase_changes_world_chunk_boundaries() {
        let flyer = Flyer::new(7, 9, 0, 12).unwrap();
        assert_eq!(flyer.world_chunk(Coord::new(8, 0, 6)), (0, 0));
        assert_eq!(flyer.world_chunk(Coord::new(9, 0, 7)), (1, 1));
    }

    #[test]
    fn chunk_list_excludes_newly_occupied_chunks() {
        let mut flyer = Flyer::with_defaults();
        flyer.set(Coord::new(15, 0, 0), piston(0, false, false, 0, false));
        flyer.set(Coord::new(15, -1, 0), Block::rod(0, false).unwrap());
        flyer.tick().unwrap(); // start delay
        let report = flyer.tick().unwrap();
        assert_eq!(report.chunks_ticked, 1);
        assert_eq!(
            flyer.get(Coord::new(16, 0, 0)).unwrap().kind(),
            Kind::PistonArm
        );
    }

    #[test]
    fn angry_moved_piston_can_activate_after_movement_finishes() {
        let mut seed = 0;
        loop {
            let mut probe = Flyer::new(0, 0, seed, 12).unwrap();
            let tick_seed = probe.next_random_u64();
            if ShuffleRng(tick_seed).next() % 2 == 1 {
                break;
            }
            seed += 1;
        }
        let mut flyer = Flyer::new(0, 0, seed, 12).unwrap();
        let owner = Coord::new(0, 0, 0);
        let angry = Coord::new(16, 0, 0);
        flyer.set(owner, piston(0, false, false, 1, false));
        flyer.set(angry, piston(0, false, true, 0, true));
        flyer.set_piston_blocks(owner, vec![angry]).unwrap();
        let mut trace = TickTrace::new(&flyer);
        let report = flyer.tick_traced(&mut trace, 1).unwrap();
        assert_eq!(report.extensions_finished, 1);
        assert_eq!(report.extensions_started, 1);
        assert_eq!(flyer.get(angry).unwrap().state(), 1);
        assert!(!flyer.get(angry).unwrap().moving());
        let actions: Vec<_> = trace
            .steps
            .iter()
            .filter(|step| step.info.stage == "piston")
            .map(|step| (step.info.active_piston, step.info.action))
            .collect();
        assert_eq!(
            actions,
            vec![
                (Some(owner), Some("finish extension")),
                (Some(angry), Some("extend"))
            ]
        );
    }

    #[test]
    fn deterministic_from_saved_state() {
        let mut first = powered_piston(false);
        first.set(Coord::new(1, 0, 0), plain(Kind::Honey));
        let mut second = Flyer::from_bytes(&first.to_bytes().unwrap()).unwrap();
        for _ in 0..4 {
            assert_eq!(first.tick().unwrap(), second.tick().unwrap());
            assert_eq!(first.to_bytes().unwrap(), second.to_bytes().unwrap());
        }
    }

    #[test]
    fn observer_powers_immediately_when_movement_finishes() {
        let mut flyer = Flyer::with_defaults();
        let owner = Coord::new(0, 0, 0);
        let observer_pos = Coord::new(2, 0, 0);
        flyer.set(owner, piston(0, false, false, 1, false));
        flyer.set(observer_pos, Block::observer(1, false, true).unwrap());
        flyer.set_piston_blocks(owner, vec![observer_pos]).unwrap();
        flyer.tick().unwrap();
        let observer = flyer.get(observer_pos).unwrap();
        assert!(!observer.moving());
        assert!(observer.powered());
        flyer.tick().unwrap();
        assert!(!flyer.get(observer_pos).unwrap().powered());
    }

    const OBSERVER: Coord = Coord { x: 0, y: 0, z: 0 };
    const FRONT: Coord = Coord { x: -1, y: 0, z: 0 };

    /// An observer with output +X, so it watches `FRONT`.
    fn watcher() -> Flyer {
        let mut flyer = Flyer::with_defaults();
        flyer.set(OBSERVER, Block::observer(0, false, false).unwrap());
        flyer
    }

    fn pulses(flyer: &mut Flyer, ticks: usize) -> Vec<bool> {
        (0..ticks)
            .map(|_| {
                flyer.tick().unwrap();
                flyer.get(OBSERVER).unwrap().powered()
            })
            .collect()
    }

    #[test]
    fn observer_pulses_once_for_a_block_moved_into_or_out_of_its_front() {
        // Pushed in from below; the later `moving` flag clear is silent.
        let mut into = watcher();
        into.set(Coord::new(-1, -2, 0), piston(2, false, false, 0, false));
        into.set(Coord::new(-1, -1, 0), plain(Kind::SmoothStone));
        into.set(Coord::new(-1, -3, 0), plain(Kind::RedstoneBlock));
        assert_eq!(pulses(&mut into, 4), [false, true, false, false]);

        let mut out = watcher();
        out.set(FRONT, plain(Kind::SmoothStone));
        out.set(Coord::new(-1, -1, 0), piston(2, false, false, 0, false));
        out.set(Coord::new(-1, -2, 0), plain(Kind::RedstoneBlock));
        assert_eq!(pulses(&mut out, 4), [false, true, false, false]);
    }

    #[test]
    fn observer_ignores_placement_and_its_output_side() {
        let mut flyer = watcher();
        flyer.set(FRONT, plain(Kind::SmoothStone));
        // A block leaving the output side is not seen.
        flyer.set(Coord::new(1, 0, 0), plain(Kind::SmoothStone));
        flyer.set(Coord::new(1, -1, 0), piston(2, false, false, 0, false));
        flyer.set(Coord::new(1, -2, 0), plain(Kind::RedstoneBlock));
        assert_eq!(pulses(&mut flyer, 3), [false, false, false]);
    }

    #[test]
    fn observer_pulses_once_per_piston_extension_and_retraction() {
        let mut flyer = watcher();
        let source = Coord::new(-1, -1, 0);
        flyer.set(FRONT, piston(4, false, false, 0, false));
        flyer.set(source, Block::rod(0, false).unwrap());
        assert_eq!(pulses(&mut flyer, 3), [false, true, false]);
        flyer.remove(source);
        assert_eq!(pulses(&mut flyer, 3), [true, false, false]);
    }

    #[test]
    fn observer_sees_another_observer_pulse_one_tick_later() {
        let mut flyer = watcher();
        flyer.set(FRONT, Block::observer(0, true, false).unwrap());
        assert_eq!(pulses(&mut flyer, 3), [true, false, false]);

        // Two observers facing each other form a two-tick clock.
        let mut clock = watcher();
        clock.set(FRONT, Block::observer(1, true, false).unwrap());
        assert_eq!(pulses(&mut clock, 4), [true, false, true, false]);
    }

    #[test]
    fn observer_sees_dispenser_activation_but_not_inventory_changes() {
        let mut flyer = watcher();
        let source = Coord::new(-1, -1, 0);
        flyer.set(FRONT, Block::dispenser(2, false).unwrap());
        flyer.set(source, plain(Kind::RedstoneBlock));
        assert_eq!(pulses(&mut flyer, 3), [true, false, false]);
        flyer.remove(source);
        assert_eq!(pulses(&mut flyer, 2), [false, false]);

        let mut hopper = watcher();
        let above = Coord::new(-1, 1, 0);
        hopper.set(above, plain(Kind::Chest));
        hopper.set(FRONT, Block::hopper(3, false).unwrap());
        let state = crate::ContainerState {
            tnt_count: 1,
            ..Default::default()
        };
        hopper.set_container_state(above, state).unwrap();
        assert_eq!(hopper.tick().unwrap().hopper_transfers, 1);
        assert!(!hopper.get(OBSERVER).unwrap().powered());
    }

    #[test]
    fn observer_powers_only_the_piston_behind_it() {
        let mut flyer = watcher();
        flyer.set(OBSERVER, Block::observer(0, true, false).unwrap());
        flyer.set(Coord::new(1, 0, 0), piston(2, false, false, 0, false));
        flyer.set(FRONT, piston(2, false, false, 0, false));
        flyer.set(Coord::new(0, 1, 0), piston(4, false, false, 0, false));
        flyer.tick().unwrap();
        assert!(flyer.get(Coord::new(1, 0, 0)).unwrap().starting());
        assert_eq!(flyer.tick().unwrap().extensions_started, 1);
        assert_eq!(flyer.get(Coord::new(1, 0, 0)).unwrap().state(), 1);
    }

    #[test]
    fn tracing_does_not_change_tick_result() {
        let mut normal = powered_piston(true);
        normal.set(Coord::new(1, 0, 0), plain(Kind::Slime));
        let mut traced = Flyer::from_bytes(&normal.to_bytes().unwrap()).unwrap();
        let mut trace = TickTrace::new(&traced);
        for tick in 1..=5 {
            assert_eq!(
                normal.tick().unwrap(),
                traced.tick_traced(&mut trace, tick).unwrap()
            );
            assert_eq!(normal.to_bytes().unwrap(), traced.to_bytes().unwrap());
        }
        assert!(trace.steps.len() >= 5);
        assert!(trace.steps.iter().all(|step| {
            step.info.stage == "chunk"
                || (step.info.stage == "piston"
                    && step.info.action.is_some_and(|action| action != "idle"))
        }));
    }

    #[test]
    fn detailed_trace_skips_idle_pistons() {
        let mut flyer = Flyer::with_defaults();
        flyer.set(Coord::new(0, 0, 0), piston(0, false, false, 0, false));
        flyer.set(Coord::new(1, 0, 3), piston(0, false, true, 0, false));
        flyer.set(Coord::new(3, 0, 0), piston(0, false, false, 2, false));
        flyer.set(Coord::new(3, -1, 0), Block::rod(0, false).unwrap());
        let mut trace = TickTrace::new(&flyer);
        flyer.tick_traced(&mut trace, 1).unwrap();
        assert!(trace.steps.iter().any(|step| step.info.stage == "chunk"));
        assert!(trace.steps.iter().all(|step| step.info.stage == "chunk"));
        assert!(!flyer.get(Coord::new(1, 0, 3)).unwrap().angry());
        let json = trace.to_json();
        assert!(!json.contains("piston_order"));
        assert!(!json.contains("\"stage\":\"piston\""));
    }

    #[test]
    fn saving_coordinate_translation_does_not_change_chunk_shuffle() {
        for seed in 0..32 {
            let mut editor = Flyer::new(7, 11, seed, 12).unwrap();
            editor.set(Coord::new(-17, 0, -3), piston(0, false, false, 0, false));
            editor.set(Coord::new(-15, 0, -3), piston(1, false, false, 0, false));
            editor.set(Coord::new(-16, 0, -3), plain(Kind::SmoothStone));
            editor.set(Coord::new(-17, -1, -3), Block::rod(0, false).unwrap());
            editor.set(Coord::new(-15, -1, -3), Block::rod(0, false).unwrap());
            editor.set(Coord::new(20, 0, -3), plain(Kind::Glass));
            let mut loaded = Flyer::from_bytes(&editor.to_bytes().unwrap()).unwrap();
            editor.tick().unwrap();
            loaded.tick().unwrap();
            assert_eq!(editor.to_bytes().unwrap(), loaded.to_bytes().unwrap());
        }
    }

    #[test]
    fn prescribed_empty_session_matches_default_tick_and_trace() {
        let mut original = powered_piston(true);
        original.set(Coord::new(1, 0, 0), plain(Kind::Slime));
        let initial = original.to_bytes().unwrap();
        let mut regular = Flyer::from_bytes(&initial).unwrap();
        let mut session = PrescribedSession::new(Flyer::from_bytes(&initial).unwrap());
        let mut interleaved = PrescribedSession::new(Flyer::from_bytes(&initial).unwrap());
        let mut regular_trace = TickTrace::new(&regular);
        let mut session_trace = session.new_trace();
        let mut interleaved_trace = interleaved.new_trace();
        for tick in 1..=5 {
            let expected = regular.tick_traced(&mut regular_trace, tick).unwrap();
            let actual = session
                .tick_traced(
                    &[],
                    PrescribedOrder::BeforeNatural,
                    &mut session_trace,
                    tick,
                )
                .unwrap();
            assert_eq!(actual.natural, expected);
            assert!(actual.actions.is_empty());
            assert_eq!(
                regular.to_bytes().unwrap(),
                session.flyer.to_bytes().unwrap()
            );
            let stress = interleaved
                .tick_traced(
                    &[],
                    PrescribedOrder::Interleaved,
                    &mut interleaved_trace,
                    tick,
                )
                .unwrap();
            assert_eq!(stress.natural, expected);
            assert!(stress.schedule_seed.is_some());
            assert!(stress.actions.is_empty());
            assert_eq!(
                regular.to_bytes().unwrap(),
                interleaved.flyer.to_bytes().unwrap()
            );
        }
        assert_eq!(regular_trace.to_json(), session_trace.to_json());
        assert_eq!(regular_trace.to_json(), interleaved_trace.to_json());
    }

    #[test]
    fn prescribed_move_uses_closure_and_load_failure_is_atomic() {
        let input = Coord::new(0, 0, 0);
        let mut flyer = Flyer::with_defaults();
        flyer.set(input, plain(Kind::Slime));
        flyer.set(Coord::new(0, 1, 0), plain(Kind::SmoothStone));
        flyer.set(Coord::new(1, 0, 0), plain(Kind::Glass));
        let before = flyer
            .blocks()
            .into_iter()
            .map(|(p, b)| (p, b.cell()))
            .collect::<Vec<_>>();
        let mut session = PrescribedSession::new(flyer);
        let failed = session
            .tick(
                &[PrescribedMove { input, max_load: 2 }],
                PrescribedOrder::Interleaved,
            )
            .unwrap();
        assert_eq!(
            failed.actions[0].outcome,
            PrescribedOutcome::Failed(PrescribedFailure::LoadExceeded {
                discovered: 3,
                limit: 2
            })
        );
        assert!(!session.has_pending_moves());
        assert_eq!(
            session
                .flyer
                .blocks()
                .into_iter()
                .map(|(p, b)| (p, b.cell()))
                .collect::<Vec<_>>(),
            before
        );

        let moved = session
            .tick(
                &[PrescribedMove { input, max_load: 3 }],
                PrescribedOrder::BeforeNatural,
            )
            .unwrap();
        assert_eq!(
            moved.actions[0].outcome,
            PrescribedOutcome::Moved { blocks: 3 }
        );
        assert!(session.flyer.get(Coord::new(1, 0, 0)).unwrap().moving());
        assert_eq!(
            session.flyer.get(Coord::new(2, 0, 0)).unwrap().kind(),
            Kind::Glass
        );
        assert_eq!(
            session.flyer.get(Coord::new(1, 1, 0)).unwrap().kind(),
            Kind::SmoothStone
        );
    }

    #[test]
    fn prescribed_observer_settlement_pulses_after_power_snapshot() {
        let observer = Coord::new(0, 0, 0);
        let mut flyer = Flyer::with_defaults();
        flyer.set(observer, Block::observer(0, false, false).unwrap());
        flyer.set(Coord::new(2, 0, 0), plain(Kind::SmoothStone));
        flyer.set(Coord::new(3, 0, 0), piston(2, false, false, 0, false));
        let mut session = PrescribedSession::new(flyer);
        let start = session
            .tick(
                &[PrescribedMove {
                    input: observer,
                    max_load: 1,
                }],
                PrescribedOrder::Interleaved,
            )
            .unwrap();
        assert!(matches!(
            start.actions[0].outcome,
            PrescribedOutcome::Moved { blocks: 1 }
        ));
        assert_eq!(
            session.flyer.get(Coord::new(1, 0, 0)).unwrap().kind(),
            Kind::Observer
        );
        assert!(session.flyer.get(Coord::new(1, 0, 0)).unwrap().moving());

        let settled = session.tick(&[], PrescribedOrder::BeforeNatural).unwrap();
        assert_eq!(settled.natural.powered_pistons, 0);
        assert_eq!(settled.settled, vec![0]);
        let observer = session.flyer.get(Coord::new(1, 0, 0)).unwrap();
        assert!(observer.powered());
        assert!(!observer.moving());

        let pulsed = session.tick(&[], PrescribedOrder::BeforeNatural).unwrap();
        assert_eq!(pulsed.natural.powered_pistons, 1);
        assert_eq!(pulsed.natural.extensions_started, 0);
        let started = session.tick(&[], PrescribedOrder::BeforeNatural).unwrap();
        assert_eq!(started.natural.extensions_started, 1);
    }

    #[test]
    fn prescribed_settle_preserves_angry_piston_through_clear_pass() {
        let input = Coord::new(0, 0, 0);
        let mut flyer = Flyer::with_defaults();
        flyer.set(input, piston(0, false, true, 0, false));
        flyer.set(Coord::new(0, -1, 0), Block::rod(0, false).unwrap());
        let mut session = PrescribedSession::new(flyer);
        let started = session
            .tick(
                &[PrescribedMove { input, max_load: 1 }],
                PrescribedOrder::BeforeNatural,
            )
            .unwrap();
        assert_eq!(
            started.actions[0].outcome,
            PrescribedOutcome::Moved { blocks: 1 }
        );
        assert!(session.flyer.get(Coord::new(1, 0, 0)).unwrap().moving());

        let settled = session.tick(&[], PrescribedOrder::BeforeNatural).unwrap();
        assert_eq!(settled.settled, vec![0]);
        assert_eq!(settled.natural.extensions_started, 1);
        assert_eq!(session.flyer.get(Coord::new(1, 0, 0)).unwrap().state(), 1);
    }

    #[test]
    fn prescribed_move_translates_moved_piston_ownership() {
        let owner = Coord::new(0, 0, 0);
        let member = Coord::new(1, 0, 0);
        let mut flyer = Flyer::with_defaults();
        flyer.set(owner, piston(0, false, false, 0, false));
        flyer.set(member, plain(Kind::SmoothStone));
        flyer.set_piston_blocks(owner, vec![member]).unwrap();
        let mut session = PrescribedSession::new(flyer);
        let report = session
            .tick(
                &[PrescribedMove {
                    input: owner,
                    max_load: 2,
                }],
                PrescribedOrder::BeforeNatural,
            )
            .unwrap();
        assert_eq!(
            report.actions[0].outcome,
            PrescribedOutcome::Moved { blocks: 2 }
        );
        assert_eq!(
            session.flyer.piston_blocks(Coord::new(1, 0, 0)),
            &[Coord::new(2, 0, 0)]
        );
    }

    #[test]
    fn prescribed_moves_reject_active_or_moving_inputs_and_guard_extraction() {
        let input = Coord::new(1, 0, 0);
        let owner = Coord::new(0, 0, 0);
        let mut flyer = Flyer::with_defaults();
        flyer.set(owner, piston(0, false, false, 1, false));
        flyer.set(input, plain(Kind::SmoothStone));
        flyer.set_piston_blocks(owner, vec![input]).unwrap();
        let mut session = PrescribedSession::new(flyer);
        let active = session
            .tick(
                &[PrescribedMove { input, max_load: 1 }],
                PrescribedOrder::BeforeNatural,
            )
            .unwrap();
        assert_eq!(
            active.actions[0].outcome,
            PrescribedOutcome::Failed(PrescribedFailure::OverlapsActiveOwner)
        );

        let mut flyer = Flyer::with_defaults();
        flyer.set(Coord::new(0, 0, 0), plain(Kind::Glass));
        let mut session = PrescribedSession::new(flyer);
        let moving = session
            .tick(
                &[
                    PrescribedMove {
                        input: Coord::new(0, 0, 0),
                        max_load: 1,
                    },
                    PrescribedMove {
                        input: Coord::new(1, 0, 0),
                        max_load: 1,
                    },
                ],
                PrescribedOrder::BeforeNatural,
            )
            .unwrap();
        assert_eq!(
            moving.actions[0].outcome,
            PrescribedOutcome::Moved { blocks: 1 }
        );
        assert_eq!(
            moving.actions[1].outcome,
            PrescribedOutcome::Failed(PrescribedFailure::MovingInput)
        );
        assert!(session.has_pending_moves());
        assert!(session.settled_flyer().is_none());
        session = match session.into_flyer() {
            Ok(_) => panic!("pending extraction unexpectedly succeeded"),
            Err(session) => session,
        };
        let settled = session.tick(&[], PrescribedOrder::BeforeNatural).unwrap();
        assert_eq!(settled.settled, vec![0]);
        assert!(session.into_flyer().is_ok());
    }

    #[test]
    fn prescribed_trace_records_order_and_action_identity() {
        for order in [
            PrescribedOrder::BeforeNatural,
            PrescribedOrder::AfterNatural,
        ] {
            let mut flyer = powered_piston(false);
            flyer.set(Coord::new(0, 0, 0), pending_piston(0));
            flyer.set(Coord::new(10, 0, 0), plain(Kind::Glass));
            let mut session = PrescribedSession::new(flyer);
            let mut trace = session.new_trace();
            session
                .tick_traced(
                    &[PrescribedMove {
                        input: Coord::new(10, 0, 0),
                        max_load: 1,
                    }],
                    order,
                    &mut trace,
                    1,
                )
                .unwrap();
            let prescribed = trace
                .steps
                .iter()
                .position(|step| {
                    step.info.stage == "prescribed" && step.info.action == Some("prescribed move")
                })
                .unwrap();
            let natural = trace
                .steps
                .iter()
                .position(|step| step.info.stage == "piston" && step.info.action == Some("extend"))
                .unwrap();
            match order {
                PrescribedOrder::BeforeNatural => assert!(prescribed < natural),
                PrescribedOrder::AfterNatural => assert!(natural < prescribed),
                PrescribedOrder::Interleaved => unreachable!(),
            }
            let step = &trace.steps[prescribed].info;
            assert_eq!(step.active_input, Some(Coord::new(10, 0, 0)));
            assert_eq!(step.prescribed_move_id, Some(0));
            assert_eq!(
                step.prescribed_order,
                Some(match order {
                    PrescribedOrder::BeforeNatural => "before_natural",
                    PrescribedOrder::AfterNatural => "after_natural",
                    PrescribedOrder::Interleaved => unreachable!(),
                })
            );
        }
    }

    #[test]
    fn interleaved_can_place_an_input_between_natural_visits() {
        let input = Coord::new(10, 0, 0);
        let mut found = false;
        for seed in 0..128 {
            let mut flyer = powered_piston(false);
            flyer.rng_state = seed;
            flyer.set(Coord::new(0, 0, 0), pending_piston(0));
            flyer.set(Coord::new(4, 0, 0), pending_piston(0));
            flyer.set(Coord::new(4, -1, 0), Block::rod(0, false).unwrap());
            flyer.set(input, plain(Kind::Glass));
            let mut session = PrescribedSession::new(flyer);
            let mut trace = session.new_trace();
            let report = session
                .tick_traced(
                    &[PrescribedMove { input, max_load: 1 }],
                    PrescribedOrder::Interleaved,
                    &mut trace,
                    0,
                )
                .unwrap();
            let order = trace
                .steps
                .iter()
                .filter_map(|step| match (step.info.stage, step.info.action) {
                    ("piston", Some(action)) if action == "extend" => Some("natural"),
                    ("prescribed", Some("prescribed move")) => Some("input"),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if order == ["natural", "input", "natural"] {
                assert!(report.schedule_seed.is_some());
                assert_eq!(report.actions.len(), 1);
                assert_eq!(report.actions[0].id, 0);
                found = true;
                break;
            }
        }
        assert!(
            found,
            "expected a deterministic intermediate event placement"
        );
    }

    #[test]
    fn interleaved_multi_input_permutations_are_deterministic_and_attempt_once() {
        let inputs = [Coord::new(10, 0, 0), Coord::new(20, 0, 0)];
        let mut observed = BTreeSet::new();
        for seed in 0..128 {
            let mut flyer = Flyer::with_defaults();
            flyer.rng_state = seed;
            for input in inputs {
                flyer.set(input, plain(Kind::Glass));
            }
            let moves = inputs.map(|input| PrescribedMove { input, max_load: 1 });
            let mut first =
                PrescribedSession::new(Flyer::from_bytes(&flyer.to_bytes().unwrap()).unwrap());
            let mut second = PrescribedSession::new(flyer);
            let mut first_trace = first.new_trace();
            let mut second_trace = second.new_trace();
            let first_report = first
                .tick_traced(&moves, PrescribedOrder::Interleaved, &mut first_trace, 0)
                .unwrap();
            let second_report = second
                .tick_traced(&moves, PrescribedOrder::Interleaved, &mut second_trace, 0)
                .unwrap();
            assert_eq!(first_report, second_report);
            assert_eq!(first_trace.to_json(), second_trace.to_json());
            assert_eq!(first_report.actions.len(), 2);
            assert_eq!(first_report.actions[0].id, 0);
            assert_eq!(first_report.actions[1].id, 1);
            observed.insert(
                first_report
                    .actions
                    .iter()
                    .map(|action| action.input)
                    .collect::<Vec<_>>(),
            );
            if observed.len() == 2 {
                break;
            }
        }
        assert_eq!(
            observed.len(),
            2,
            "both execution permutations should be reachable"
        );
    }

    #[test]
    fn interleaved_natural_intermediate_load_failure_is_between_successful_endpoints() {
        fn run(seed: u64, order: PrescribedOrder) -> (PrescribedTickReport, TickTrace) {
            let owner = Coord::new(0, 0, 0);
            let moved = Coord::new(2, 0, 0);
            let second_piston = Coord::new(2, -1, 0);
            let input = Coord::new(3, 0, 0);
            let mut flyer = Flyer::with_defaults();
            flyer.rng_state = seed;
            flyer.set(owner, piston(0, false, false, 1, false));
            flyer.set(Coord::new(1, 0, 0), plain(Kind::PistonArm));
            flyer.set(moved, Block::plain(Kind::SmoothStone, true).unwrap());
            flyer.set(second_piston, pending_piston(2));
            flyer.set(Coord::new(2, -2, 0), Block::rod(0, false).unwrap());
            flyer.set(input, plain(Kind::Slime));
            flyer.set_piston_blocks(owner, vec![moved]).unwrap();
            let mut session = PrescribedSession::new(flyer);
            let mut trace = session.new_trace();
            let report = session
                .tick_traced(
                    &[PrescribedMove { input, max_load: 1 }],
                    order,
                    &mut trace,
                    0,
                )
                .unwrap();
            (report, trace)
        }

        let owner = Coord::new(0, 0, 0);
        let second_piston = Coord::new(2, -1, 0);
        let input = Coord::new(3, 0, 0);
        let mut found = false;
        for seed in 0..128 {
            let (interleaved, trace) = run(seed, PrescribedOrder::Interleaved);
            let order = trace
                .steps
                .iter()
                .filter_map(|step| match (step.info.active_piston, step.info.action) {
                    (Some(pos), Some("finish extension")) if pos == owner => Some("finish-a"),
                    (Some(pos), Some("extend")) if pos == second_piston => Some("extend-b"),
                    (_, Some("prescribed move failed"))
                        if step.info.active_input == Some(input) =>
                    {
                        Some("input-failed")
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            if order != ["finish-a", "input-failed", "extend-b"] {
                continue;
            }

            let (before, _) = run(seed, PrescribedOrder::BeforeNatural);
            let (after, _) = run(seed, PrescribedOrder::AfterNatural);
            for endpoint in [&before, &after] {
                assert_eq!(endpoint.natural.extension_failures, 0);
                assert_eq!(endpoint.natural.extensions_finished, 1);
                assert_eq!(endpoint.natural.extensions_started, 1);
                assert_eq!(
                    endpoint.actions[0].outcome,
                    PrescribedOutcome::Moved { blocks: 1 }
                );
            }
            assert_eq!(interleaved.natural.extension_failures, 0);
            assert_eq!(interleaved.natural.extensions_finished, 1);
            assert_eq!(interleaved.natural.extensions_started, 1);
            assert_eq!(
                interleaved.actions[0].outcome,
                PrescribedOutcome::Failed(PrescribedFailure::LoadExceeded {
                    discovered: 2,
                    limit: 1,
                })
            );
            found = true;
            break;
        }
        assert!(
            found,
            "expected a schedule where only the intermediate input exceeds its load cap"
        );
    }

    #[test]
    fn browser_snapshot_origin_keeps_motion_continuous() {
        let mut live = Flyer::new(0, 0, 2, 12).unwrap();
        live.set(Coord::new(0, 0, 0), piston(0, false, false, 0, false));
        live.set(Coord::new(1, 0, 1), piston(1, true, false, 0, false));
        live.set(Coord::new(0, 0, 1), plain(Kind::Slime));
        live.set(Coord::new(1, 0, 0), plain(Kind::Slime));
        live.set(
            Coord::new(0, 1, 1),
            Block::observer(3, true, false).unwrap(),
        );
        live.set(
            Coord::new(1, 1, 0),
            Block::observer(3, false, false).unwrap(),
        );
        let mut cached = Flyer::from_bytes(&live.to_bytes().unwrap()).unwrap();
        let mut origin = (0i128, 0i128, 0i128);
        for _ in 0..100 {
            live.tick().unwrap();
            cached.tick().unwrap();
            let shift = cached.normalization_shift();
            cached = Flyer::from_bytes(&cached.to_bytes().unwrap()).unwrap();
            origin.0 -= shift.0;
            origin.1 -= shift.1;
            origin.2 -= shift.2;
            let mut actual = cached
                .blocks()
                .into_iter()
                .map(|(pos, block)| {
                    (
                        (
                            pos.x as i128 + origin.0,
                            pos.y as i128 + origin.1,
                            pos.z as i128 + origin.2,
                        ),
                        block.cell(),
                    )
                })
                .collect::<Vec<_>>();
            let mut expected = live
                .blocks()
                .into_iter()
                .map(|(pos, block)| ((pos.x as i128, pos.y as i128, pos.z as i128), block.cell()))
                .collect::<Vec<_>>();
            actual.sort();
            expected.sort();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn hopper_pulls_then_pushes_one_tnt_each_eight_ticks() {
        let mut flyer = Flyer::with_defaults();
        let source = Coord::new(0, 1, 0);
        let hopper = Coord::new(0, 0, 0);
        let target = Coord::new(1, 0, 0);
        flyer.set(source, plain(Kind::Chest));
        flyer.set(hopper, Block::hopper(0, false).unwrap());
        flyer.set(target, plain(Kind::Chest));
        flyer
            .set_container_state(
                source,
                crate::ContainerState {
                    tnt_count: 2,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(flyer.tick().unwrap().hopper_transfers, 1);
        assert_eq!(flyer.container_state(source).tnt_count, 1);
        assert_eq!(flyer.container_state(source).cooldown, 0);
        assert_eq!(flyer.container_state(hopper).tnt_count, 1);
        for _ in 0..7 {
            assert_eq!(flyer.tick().unwrap().hopper_transfers, 0);
        }
        assert_eq!(flyer.tick().unwrap().hopper_transfers, 1);
        assert_eq!(flyer.container_state(hopper).tnt_count, 0);
        assert_eq!(flyer.container_state(target).tnt_count, 1);
        assert_eq!(flyer.container_state(target).cooldown, 0);
    }

    #[test]
    fn hopper_pull_sets_cooldown_only_on_the_receiving_hopper() {
        let mut flyer = Flyer::with_defaults();
        let source = Coord::new(0, 1, 0);
        let target = Coord::new(0, 0, 0);
        flyer.set(source, Block::hopper(1, false).unwrap());
        flyer.set(target, Block::hopper(0, false).unwrap());
        flyer
            .set_container_state(
                source,
                crate::ContainerState {
                    tnt_count: 1,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(flyer.tick().unwrap().hopper_transfers, 1);
        assert_eq!(flyer.container_state(source).tnt_count, 0);
        assert_eq!(flyer.container_state(source).cooldown, 0);
        assert_eq!(flyer.container_state(target).tnt_count, 1);
        assert_eq!(flyer.container_state(target).cooldown, 8);
    }

    #[test]
    fn tnt_explodes_on_exactly_step_forty() {
        let mut flyer = Flyer::with_defaults();
        let target = Coord::new(1, 0, 0);
        flyer.set(target, plain(Kind::Slime));
        flyer.set(Coord::new(0, -1, 0), plain(Kind::SmoothStone));
        flyer
            .add_primed_tnt(crate::PrimedTnt::new(
                Coord::new(0, 0, 0),
                crate::TNT_FUSE_TICKS,
            ))
            .unwrap();
        for _ in 1..40 {
            assert_eq!(flyer.tick().unwrap().tnt_detonations, 0);
        }
        assert!(flyer.get(target).is_some());
        assert_eq!(flyer.tick().unwrap().tnt_detonations, 1);
        assert!(flyer.get(target).is_none());
    }

    fn explode_at_origin(flyer: &mut Flyer) {
        flyer
            .add_primed_tnt(crate::PrimedTnt::new(Coord::new(0, 0, 0), 1))
            .unwrap();
        flyer.tick().unwrap();
    }

    #[test]
    fn craters_are_seeded_and_leave_piston_order_alone() {
        let crater = |seed| {
            let mut flyer = Flyer::new(0, 0, seed, 12).unwrap();
            for x in -4..=4 {
                for y in -4..=4 {
                    for z in -4..=4 {
                        flyer.set(Coord::new(x, y, z), plain(Kind::Glass));
                    }
                }
            }
            explode_at_origin(&mut flyer);
            let mut without_tnt = Flyer::new(0, 0, seed, 12).unwrap();
            without_tnt.tick().unwrap();
            assert_eq!(flyer.rng_state, without_tnt.rng_state);
            flyer.blocks()
        };
        assert_eq!(crater(7), crater(7));
        assert_ne!(crater(7), crater(8));
    }

    #[test]
    fn destroying_either_half_of_a_piston_removes_both_and_releases_its_load() {
        for arm_hit in [false, true] {
            let mut flyer = Flyer::with_defaults();
            // One half sits at x=2 and the other at x=3; only the named one is hit.
            let (near, far, direction) = if arm_hit { (2, 3, 1) } else { (2, 3, 0) };
            let (base, arm) = if arm_hit { (far, near) } else { (near, far) };
            let base = Coord::new(base, 0, 0);
            let arm = Coord::new(arm, 0, 0);
            let load = Coord::new(40, 0, 0);
            flyer.set(base, piston(direction, false, false, 1, false));
            flyer.set(arm, plain(Kind::PistonArm));
            flyer.set(load, plain(Kind::Slime).with_moving(true));
            flyer.set_piston_blocks(base, vec![load]).unwrap();
            let mut destroyed = HashSet::new();
            let hit = if arm_hit { arm } else { base };
            flyer
                .destroy_blocks(BTreeSet::from([hit]), &mut destroyed)
                .unwrap();
            assert!(flyer.get(base).is_none() && flyer.get(arm).is_none());
            assert!(flyer.piston_blocks(base).is_empty());
            assert!(!flyer.get(load).unwrap().moving());
        }
    }

    #[test]
    fn exploded_prescribed_destination_is_dropped_from_pending_move() {
        let mut flyer = Flyer::with_defaults();
        flyer.set(Coord::new(1, 0, 0), plain(Kind::Slime));
        flyer
            .add_primed_tnt(crate::PrimedTnt::new(Coord::new(0, 0, 0), 2))
            .unwrap();
        let mut session = PrescribedSession::new(flyer);
        let input = PrescribedMove {
            input: Coord::new(1, 0, 0),
            max_load: 1,
        };
        session
            .tick(&[input], PrescribedOrder::AfterNatural)
            .unwrap();
        session.tick(&[], PrescribedOrder::AfterNatural).unwrap();
        assert!(session.settled_flyer().unwrap().blocks().is_empty());
    }

    #[test]
    fn dispenser_fires_on_power_edge_and_primes_tnt_for_forty_ticks() {
        let mut flyer = Flyer::with_defaults();
        let dispenser = Coord::new(1, 0, 0);
        flyer.set(dispenser, Block::dispenser(0, false).unwrap());
        flyer.set(Coord::new(0, 0, 0), plain(Kind::RedstoneBlock));
        flyer
            .set_container_state(
                dispenser,
                crate::ContainerState {
                    tnt_count: 2,
                    ..Default::default()
                },
            )
            .unwrap();

        let report = flyer.tick().unwrap();
        assert_eq!(report.tnt_dispensed, 1);
        assert_eq!(flyer.container_state(dispenser).tnt_count, 1);
        let launched = flyer.primed_tnt()[0];
        assert_eq!(launched.position, Coord::new(2, 0, 0));
        assert_eq!((launched.x_offset, launched.z_offset), (0.5, 0.5));
        assert_eq!(launched.vy, 0.2);
        assert!((launched.vx.hypot(launched.vz) - 0.02).abs() < 1e-12);
        assert_eq!(flyer.tick().unwrap().tnt_dispensed, 0);
        for _ in 0..38 {
            assert_eq!(flyer.tick().unwrap().tnt_detonations, 0);
        }
        assert_eq!(flyer.tick().unwrap().tnt_detonations, 1);
        assert!(flyer.primed_tnt().is_empty());
    }

    fn tnt_at(y: i64) -> Flyer {
        let mut flyer = Flyer::with_defaults();
        flyer
            .add_primed_tnt(crate::PrimedTnt::new(Coord::new(0, y, 0), 40))
            .unwrap();
        flyer
    }

    fn height(entity: crate::PrimedTnt) -> f64 {
        entity.position.y as f64 + entity.y_offset
    }

    #[test]
    fn primed_tnt_falls_two_game_ticks_per_step() {
        // Closed form of `vy -= 0.04; y += vy; vy *= 0.98` after n game ticks.
        let fallen = |n: i32| 2.0 * f64::from(n) - 98.0 * (1.0 - 0.98_f64.powi(n));
        let mut flyer = tnt_at(100);
        for _ in 0..5 {
            flyer.tick().unwrap();
        }
        let mut entity = flyer.primed_tnt()[0];
        assert!((height(entity) - (100.0 - fallen(10))).abs() < 1e-9);
        // The fuse ends on step 40, so follow the fall on its own.
        for _ in 5..40 {
            flyer.move_primed_tnt(&mut entity);
        }
        assert!((height(entity) - (100.0 - fallen(80))).abs() < 1e-9);
    }

    #[test]
    fn primed_tnt_lands_and_falls_again_without_support() {
        let mut flyer = tnt_at(4);
        let support = Coord::new(0, 0, 0);
        flyer.set(support, plain(Kind::Glass));
        flyer.set(Coord::new(0, 2, 0), plain(Kind::Slime).with_moving(true));
        for _ in 0..10 {
            flyer.tick().unwrap();
        }
        assert_eq!(
            flyer.primed_tnt(),
            &[crate::PrimedTnt::new(Coord::new(0, 1, 0), 30)]
        );
        flyer.remove(support);
        flyer.tick().unwrap();
        assert!(height(flyer.primed_tnt()[0]) < 1.0);
    }

    #[test]
    fn primed_tnt_checks_every_crossed_cell() {
        let mut flyer = tnt_at(10);
        flyer.set(Coord::new(0, 8, 0), plain(Kind::Glass));
        let mut entity = flyer.primed_tnt()[0];
        entity.vy = -1.96;
        flyer.move_primed_tnt(&mut entity);
        assert_eq!(entity, crate::PrimedTnt::new(Coord::new(0, 9, 0), 40));
    }

    #[test]
    fn primed_tnt_drifts_with_drag() {
        let flyer = tnt_at(100);
        let mut entity = flyer.primed_tnt()[0];
        (entity.vx, entity.vz) = (0.02, -0.02);
        for _ in 0..40 {
            flyer.move_primed_tnt(&mut entity);
        }
        // Sum of 0.02 * 0.98^n over 80 game ticks.
        let travelled = 1.0 - 0.98_f64.powi(80);
        let x = entity.position.x as f64 + entity.x_offset;
        let z = entity.position.z as f64 + entity.z_offset;
        assert!((x - 0.5 - travelled).abs() < 1e-9);
        assert!((z - 0.5 + travelled).abs() < 1e-9);
    }

    #[test]
    fn primed_tnt_collides_with_walls_and_ceilings() {
        for sign in [1, -1] {
            let mut flyer = tnt_at(0);
            flyer.set(Coord::new(0, -1, 0), plain(Kind::Glass));
            flyer.set(Coord::new(sign, 0, 0), plain(Kind::Glass));
            flyer.set(Coord::new(0, 0, sign), plain(Kind::Glass));
            flyer.set(Coord::new(0, 1, 0), plain(Kind::Glass));
            let mut entity = flyer.primed_tnt()[0];
            entity.vx = 0.02 * sign as f64;
            entity.vz = 0.02 * sign as f64;
            entity.vy = 0.2;
            flyer.move_primed_tnt(&mut entity);
            flyer.move_primed_tnt(&mut entity);
            assert_eq!(entity.position, Coord::new(0, 0, 0));
            let stopped = 0.5 + 0.01 * sign as f64;
            assert!((entity.x_offset - stopped).abs() < 1e-12);
            assert!((entity.z_offset - stopped).abs() < 1e-12);
            assert_eq!((entity.vx, entity.vz), (0.0, 0.0));
            assert!(entity.y_offset <= 0.02 + 1e-12);
        }
    }

    #[test]
    fn blasts_use_the_horizontal_position() {
        // Targets seven cells either side of the TNT's cell: only the one it is
        // off centre towards is ever within reach.
        for (x_offset, near) in [(0.99, 7), (0.01, -7)] {
            let (near, far) = (Coord::new(near, 0, 0), Coord::new(-near, 0, 0));
            let mut reached = false;
            for seed in 0..40 {
                let mut flyer = Flyer::new(0, 0, seed, 12).unwrap();
                flyer.set(Coord::new(0, -1, 0), plain(Kind::SmoothStone));
                flyer.set(near, plain(Kind::Slime));
                flyer.set(far, plain(Kind::Slime));
                let mut entity = crate::PrimedTnt::new(Coord::new(0, 0, 0), 1);
                entity.x_offset = x_offset;
                flyer.add_primed_tnt(entity).unwrap();
                flyer.tick().unwrap();
                reached |= flyer.get(near).is_none();
                assert!(flyer.get(far).is_some());
            }
            assert!(reached);
        }
    }

    #[test]
    fn launch_angles_are_seeded_and_differ_between_dispensers() {
        let launch = |seed| {
            let mut flyer = Flyer::new(0, 0, seed, 12).unwrap();
            flyer.set(Coord::new(0, 0, 0), plain(Kind::RedstoneBlock));
            for (x, direction) in [(1, 0), (-1, 1)] {
                let pos = Coord::new(x, 0, 0);
                flyer.set(pos, Block::dispenser(direction, false).unwrap());
                let state = crate::ContainerState {
                    tnt_count: 1,
                    ..Default::default()
                };
                flyer.set_container_state(pos, state).unwrap();
            }
            flyer.tick().unwrap();
            flyer.primed_tnt().to_vec()
        };
        assert_eq!(launch(7), launch(7));
        assert_ne!(launch(7), launch(8));
        assert_ne!(launch(7)[0].vx, launch(7)[1].vx);
    }

    #[test]
    fn primed_tnt_explodes_where_it_fell_to() {
        let mut flyer = tnt_at(100);
        let (start, end) = (Coord::new(1, 100, 0), Coord::new(1, 18, 0));
        flyer.set(start, plain(Kind::Slime));
        flyer.set(end, plain(Kind::Slime));
        for _ in 0..40 {
            flyer.tick().unwrap();
        }
        assert!(flyer.primed_tnt().is_empty());
        assert!(flyer.get(start).is_some());
        assert!(flyer.get(end).is_none());
    }

    #[test]
    fn falling_tnt_resumes_from_a_saved_file() {
        let mut flyer = tnt_at(100);
        flyer.set(Coord::new(0, 0, 0), plain(Kind::Glass));
        for _ in 0..5 {
            flyer.tick().unwrap();
        }
        let saved = flyer.to_bytes().unwrap();
        assert_eq!(saved[4], 3);
        let mut loaded = Flyer::from_bytes(&saved).unwrap();
        for _ in 0..5 {
            flyer.tick().unwrap();
            loaded.tick().unwrap();
        }
        assert_eq!(flyer.to_bytes().unwrap(), loaded.to_bytes().unwrap());
    }

    #[test]
    fn drifting_tnt_resumes_from_a_saved_file() {
        let mut entity = crate::PrimedTnt::new(Coord::new(0, 5, 0), 40);
        (entity.vx, entity.vy, entity.vz) = (0.012, 0.2, -0.016);
        let mut flyer = Flyer::with_defaults();
        flyer.set(Coord::new(0, 0, 0), plain(Kind::Glass));
        flyer.add_primed_tnt(entity).unwrap();
        for steps in [0, 5] {
            for _ in 0..steps {
                flyer.tick().unwrap();
            }
            let saved = flyer.to_bytes().unwrap();
            assert_eq!(saved[4], 4);
            let mut loaded = Flyer::from_bytes(&saved).unwrap();
            assert_eq!(loaded.to_bytes().unwrap(), saved);
            loaded.tick().unwrap();
            flyer.tick().unwrap();
            assert_eq!(loaded.to_bytes().unwrap(), flyer.to_bytes().unwrap());
            flyer = loaded;
        }
    }

    #[test]
    fn pistons_cannot_move_container_blocks() {
        let mut flyer = Flyer::with_defaults();
        flyer.set(Coord::new(0, 0, 0), piston(0, false, false, 0, false));
        flyer.set(Coord::new(0, -1, 0), Block::rod(0, false).unwrap());
        flyer.set(Coord::new(1, 0, 0), plain(Kind::Chest));
        flyer
            .set_container_state(
                Coord::new(1, 0, 0),
                crate::ContainerState {
                    tnt_count: 12,
                    ..Default::default()
                },
            )
            .unwrap();
        flyer.tick().unwrap(); // start delay
        let report = flyer.tick().unwrap();
        assert_eq!(report.extension_failures, 1);
        assert_eq!(flyer.get(Coord::new(1, 0, 0)).unwrap().kind(), Kind::Chest);
        assert_eq!(flyer.container_state(Coord::new(1, 0, 0)).tnt_count, 12);
    }

    #[test]
    fn pistons_move_dispensers_and_keep_inventory() {
        let mut flyer = Flyer::with_defaults();
        let piston_pos = Coord::new(0, 0, 0);
        let slime = Coord::new(1, 0, 0);
        let dispenser = Coord::new(1, 1, 0);
        flyer.set(piston_pos, piston(0, false, false, 0, false));
        flyer.set(Coord::new(0, -1, 0), Block::rod(0, false).unwrap());
        flyer.set(slime, plain(Kind::Slime));
        flyer.set(dispenser, Block::dispenser(0, false).unwrap());
        flyer
            .set_container_state(
                dispenser,
                crate::ContainerState {
                    tnt_count: 12,
                    ..Default::default()
                },
            )
            .unwrap();

        flyer.tick().unwrap(); // start delay
        let report = flyer.tick().unwrap();
        assert_eq!(report.blocks_moved, 2);
        assert_eq!(
            flyer.get(Coord::new(1, 0, 0)).unwrap().kind(),
            Kind::PistonArm
        );
        let moved_slime = Coord::new(2, 0, 0);
        let moved_dispenser = Coord::new(2, 1, 0);
        assert_eq!(flyer.get(moved_slime).unwrap().kind(), Kind::Slime);
        assert_eq!(flyer.get(moved_dispenser).unwrap().kind(), Kind::Dispenser);
        assert_eq!(flyer.container_state(moved_dispenser).tnt_count, 12);
    }
}
