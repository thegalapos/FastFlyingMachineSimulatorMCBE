//! Chunk-oriented storage and versioned file I/O for Bedrock flying machines.
//! Storage and simulation for Bedrock flying machines.

pub mod debug;
pub mod sim;
pub use sim::{
    PrescribedActionResult, PrescribedFailure, PrescribedMove, PrescribedOrder, PrescribedOutcome,
    PrescribedSession, PrescribedTickReport, TickReport,
};
#[cfg(target_arch = "wasm32")]
mod wasm;

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;

const MAGIC: &[u8; 4] = b"FFLY";
const VERSION: u16 = 2;
/// Written only when primed TNT has a nonzero `y_offset` or `vy`.
const MOTION_VERSION: u16 = 3;
/// Written only when primed TNT moves upward or horizontally, or is off centre.
const DRIFT_VERSION: u16 = 4;
/// Written only when some piston has a pending start. Laid out as version 4.
const START_VERSION: u16 = 5;
const START_PENDING: u16 = 1 << 12;
/// Written only when some observer has bedrock20 timing bits. Laid out as
/// version 4.
const OBSERVER_VERSION: u16 = 6;
const OBSERVER_HELD: u16 = 1 << 9;
const OBSERVER_PENDING: u16 = 1 << 10;
const OBSERVER_QUEUED: u16 = 1 << 11;
/// Above the speed gravity and drag can reach (1.96 blocks per game tick).
const MAX_TNT_SPEED: f64 = 2.0;
/// Four seconds at 10 simulator steps per second.
pub const TNT_FUSE_TICKS: u8 = 40;
const LEGACY_TNT_FUSE_TICKS: u8 = 80;

#[derive(Debug)]
pub enum Error {
    Format(String),
    Io(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Format(message) => write!(f, "{message}"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Format(message.into())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Coord {
    pub x: i64,
    pub y: i64,
    pub z: i64,
}

impl Coord {
    pub const fn new(x: i64, y: i64, z: i64) -> Self {
        Self { x, y, z }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Kind {
    Slime = 1,
    Honey = 2,
    SmoothStone = 3,
    Glass = 4,
    GlazedTerracotta = 5,
    RedstoneBlock = 6,
    Observer = 7,
    Rod = 8,
    Piston = 9,
    PistonArm = 10,
    Hopper = 11,
    Chest = 12,
    Dispenser = 13,
}

impl TryFrom<u16> for Kind {
    type Error = Error;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Slime),
            2 => Ok(Self::Honey),
            3 => Ok(Self::SmoothStone),
            4 => Ok(Self::Glass),
            5 => Ok(Self::GlazedTerracotta),
            6 => Ok(Self::RedstoneBlock),
            7 => Ok(Self::Observer),
            8 => Ok(Self::Rod),
            9 => Ok(Self::Piston),
            10 => Ok(Self::PistonArm),
            11 => Ok(Self::Hopper),
            12 => Ok(Self::Chest),
            13 => Ok(Self::Dispenser),
            _ => Err(invalid(format!("unknown block kind: {value}"))),
        }
    }
}

pub const fn container_capacity(kind: Kind) -> u16 {
    match kind {
        Kind::Hopper => 320,
        Kind::Chest => 1728,
        Kind::Dispenser => 576,
        _ => 0,
    }
}

/// The same 16-bit cell encoding is used in memory and on disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Block(u16);

impl Block {
    pub fn plain(kind: Kind, moving: bool) -> Result<Self, Error> {
        if matches!(
            kind,
            Kind::Observer | Kind::Rod | Kind::Piston | Kind::Hopper | Kind::Dispenser
        ) {
            return Err(invalid("this kind requires a directional constructor"));
        }
        Ok(Self(kind as u16 | ((moving as u16) << 4)))
    }

    pub fn observer(direction: u8, powered: bool, moving: bool) -> Result<Self, Error> {
        Self::direction_check(direction)?;
        Ok(Self(
            Kind::Observer as u16
                | ((moving as u16) << 4)
                | ((direction as u16) << 5)
                | ((powered as u16) << 8),
        ))
    }

    pub fn rod(direction: u8, moving: bool) -> Result<Self, Error> {
        Self::direction_check(direction)?;
        Ok(Self(
            Kind::Rod as u16 | ((moving as u16) << 4) | ((direction as u16) << 5),
        ))
    }

    pub fn piston(
        direction: u8,
        sticky: bool,
        angry: bool,
        state: u8,
        moving: bool,
    ) -> Result<Self, Error> {
        Self::direction_check(direction)?;
        if state > 3 {
            return Err(invalid("piston state must be 0..3"));
        }
        Ok(Self(
            Kind::Piston as u16
                | ((moving as u16) << 4)
                | ((direction as u16) << 5)
                | ((sticky as u16) << 8)
                | ((angry as u16) << 9)
                | ((state as u16) << 10),
        ))
    }

    pub fn hopper(direction: u8, moving: bool) -> Result<Self, Error> {
        Self::container(Kind::Hopper, direction, moving)
    }

    pub fn dispenser(direction: u8, moving: bool) -> Result<Self, Error> {
        Self::container(Kind::Dispenser, direction, moving)
    }

    fn container(kind: Kind, direction: u8, moving: bool) -> Result<Self, Error> {
        Self::direction_check(direction)?;
        Ok(Self(
            kind as u16 | ((moving as u16) << 4) | ((direction as u16) << 5),
        ))
    }

    fn direction_check(direction: u8) -> Result<(), Error> {
        if direction > 5 {
            Err(invalid("direction must be 0..5"))
        } else {
            Ok(())
        }
    }

    pub fn from_cell(cell: u16) -> Result<Self, Error> {
        if cell & 0xe000 != 0 {
            return Err(invalid("nonzero reserved cell bits"));
        }
        let kind = Kind::try_from(cell & 15)?;
        if cell & START_PENDING != 0 && kind != Kind::Piston {
            return Err(invalid("only pistons can have a pending start"));
        }
        let direction = (cell >> 5) & 7;
        let bit8 = cell & 0x100 != 0;
        let angry = cell & 0x200 != 0;
        let state = (cell >> 10) & 3;
        match kind {
            Kind::Observer => {
                // `angry` is the held bit and `state` the pending and queued bits.
                if direction > 5 || (angry && !bit8) {
                    return Err(invalid("observer has unsupported state bits"));
                }
            }
            Kind::Rod => {
                if direction > 5 || bit8 || angry || state != 0 {
                    return Err(invalid("rod has unsupported state bits"));
                }
            }
            Kind::Piston => {
                if direction > 5 {
                    return Err(invalid("piston has invalid direction"));
                }
            }
            Kind::Hopper | Kind::Dispenser => {
                if direction > 5 || bit8 || angry || state != 0 {
                    return Err(invalid("container has unsupported state bits"));
                }
            }
            _ => {
                if direction != 0 || bit8 || angry || state != 0 {
                    return Err(invalid("plain block has unsupported state bits"));
                }
            }
        }
        Ok(Self(cell))
    }

    pub fn cell(self) -> u16 {
        self.0
    }
    pub fn kind(self) -> Kind {
        Kind::try_from(self.0 & 15).expect("validated cell")
    }
    pub fn moving(self) -> bool {
        self.0 & 16 != 0
    }
    pub fn with_moving(self, moving: bool) -> Self {
        Self((self.0 & !16) | ((moving as u16) << 4))
    }
    pub fn direction(self) -> u8 {
        ((self.0 >> 5) & 7) as u8
    }
    pub fn powered(self) -> bool {
        self.kind() == Kind::Observer && self.0 & 0x100 != 0
    }
    pub fn sticky(self) -> bool {
        self.kind() == Kind::Piston && self.0 & 0x100 != 0
    }
    pub fn angry(self) -> bool {
        self.kind() == Kind::Piston && self.0 & 0x200 != 0
    }
    pub fn state(self) -> u8 {
        if self.kind() == Kind::Piston {
            ((self.0 >> 10) & 3) as u8
        } else {
            0
        }
    }
    /// A powered observer in the second of its two lit game ticks (bedrock20).
    pub fn held(self) -> bool {
        self.kind() == Kind::Observer && self.0 & OBSERVER_HELD != 0
    }
    /// An observer that detected an update and has yet to light for it.
    pub fn pending(self) -> bool {
        self.kind() == Kind::Observer && self.0 & (OBSERVER_PENDING | OBSERVER_QUEUED) != 0
    }
    /// A pending observer that lights at the next P-tick.
    pub fn due(self) -> bool {
        self.kind() == Kind::Observer && self.0 & OBSERVER_PENDING != 0
    }
    /// A pending detection made on a C-tick; it becomes due at the next P-tick.
    pub fn queued(self) -> bool {
        self.kind() == Kind::Observer && self.0 & OBSERVER_QUEUED != 0
    }
    /// No effect on blocks other than observers.
    pub fn with_queued(self, queued: bool) -> Self {
        if self.kind() != Kind::Observer {
            return self;
        }
        Self((self.0 & !OBSERVER_QUEUED) | if queued { OBSERVER_QUEUED } else { 0 })
    }
    /// Turn an observer on or off, keeping its pending detections.
    pub(crate) fn with_powered(self, powered: bool) -> Self {
        debug_assert_eq!(self.kind(), Kind::Observer);
        let cell = self.0 & !(0x100 | OBSERVER_HELD);
        Self(cell | ((powered as u16) << 8))
    }
    /// Set the `held` and `due` bits; `held` requires a powered observer. No
    /// effect on other blocks.
    pub fn with_observer_timing(self, held: bool, due: bool) -> Self {
        if self.kind() != Kind::Observer {
            return self;
        }
        let mut cell = self.0 & !(OBSERVER_HELD | OBSERVER_PENDING);
        if held && self.powered() {
            cell |= OBSERVER_HELD;
        }
        if due {
            cell |= OBSERVER_PENDING;
        }
        Self(cell)
    }
    /// A piston that was powered while retracted and extends at its next turn.
    pub fn starting(self) -> bool {
        self.kind() == Kind::Piston && self.0 & START_PENDING != 0
    }
    /// No effect on blocks other than pistons.
    pub fn with_starting(self, starting: bool) -> Self {
        if self.kind() != Kind::Piston {
            return self;
        }
        Self((self.0 & !START_PENDING) | if starting { START_PENDING } else { 0 })
    }
}

/// A 16x16x16 dense array, allocated only when the subchunk contains a block.
pub struct Section {
    cells: Box<[u16; 4096]>,
    occupied: usize,
}

impl Section {
    fn new() -> Self {
        Self {
            cells: Box::new([0; 4096]),
            occupied: 0,
        }
    }

    pub fn get(&self, local_index: usize) -> Option<Block> {
        let cell = self.cells[local_index];
        (cell != 0).then_some(Block(cell))
    }

    pub fn occupied_count(&self) -> usize {
        self.occupied
    }

    pub fn cells(&self) -> &[u16; 4096] {
        &self.cells
    }

    fn put(&mut self, local_index: usize, cell: u16) -> Option<Block> {
        let old = std::mem::replace(&mut self.cells[local_index], cell);
        if old == 0 && cell != 0 {
            self.occupied += 1;
        }
        if old != 0 && cell == 0 {
            self.occupied -= 1;
        }
        (old != 0).then_some(Block(old))
    }
}

#[derive(Default)]
pub struct ChunkColumn {
    sections: BTreeMap<i64, Section>,
}

impl ChunkColumn {
    pub fn sections(&self) -> &BTreeMap<i64, Section> {
        &self.sections
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct DiskCoord {
    x: u64,
    y: u64,
    z: u64,
}

impl DiskCoord {
    fn from_reader(reader: &mut Reader<'_>) -> Result<Self, Error> {
        Ok(Self {
            x: reader.varint()?,
            y: reader.varint()?,
            z: reader.varint()?,
        })
    }

    fn write(self, output: &mut Vec<u8>) {
        write_varint(output, self.x);
        write_varint(output, self.y);
        write_varint(output, self.z);
    }

    fn to_coord(self) -> Result<Coord, Error> {
        Ok(Coord::new(
            i64::try_from(self.x).map_err(|_| invalid("X exceeds Rust coordinate range"))?,
            i64::try_from(self.y).map_err(|_| invalid("Y exceeds Rust coordinate range"))?,
            i64::try_from(self.z).map_err(|_| invalid("Z exceeds Rust coordinate range"))?,
        ))
    }
}

/// In-memory layout: 16x16 X/Z chunk columns containing 16-cube subchunks.
pub struct Flyer {
    pub phase_x: u8,
    pub phase_z: u8,
    pub rng_state: u64,
    pub push_limit: u64,
    columns: BTreeMap<(i64, i64), ChunkColumn>,
    piston_blocks: BTreeMap<Coord, Vec<Coord>>,
    containers: BTreeMap<Coord, ContainerState>,
    primed_tnt: Vec<PrimedTnt>,
    occupied: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ContainerState {
    pub tnt_count: u16,
    pub cooldown: u8,
    pub powered: bool,
}

/// The TNT is centred at `position.x + x_offset`, `position.z + z_offset` and
/// its bottom is at height `position.y + y_offset`. Velocities are in blocks per
/// game tick.
#[derive(Clone, Copy, Debug)]
pub struct PrimedTnt {
    pub position: Coord,
    pub fuse: u8,
    pub y_offset: f64,
    pub vy: f64,
    pub x_offset: f64,
    pub z_offset: f64,
    pub vx: f64,
    pub vz: f64,
}

impl PrimedTnt {
    /// TNT at rest, centred at the bottom of a cell.
    pub const fn new(position: Coord, fuse: u8) -> Self {
        Self {
            position,
            fuse,
            y_offset: 0.0,
            vy: 0.0,
            x_offset: 0.5,
            z_offset: 0.5,
            vx: 0.0,
            vz: 0.0,
        }
    }
}

impl Ord for PrimedTnt {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.position, self.fuse)
            .cmp(&(other.position, other.fuse))
            .then_with(|| self.y_offset.total_cmp(&other.y_offset))
            .then_with(|| self.vy.total_cmp(&other.vy))
            .then_with(|| self.x_offset.total_cmp(&other.x_offset))
            .then_with(|| self.z_offset.total_cmp(&other.z_offset))
            .then_with(|| self.vx.total_cmp(&other.vx))
            .then_with(|| self.vz.total_cmp(&other.vz))
    }
}

impl PartialOrd for PrimedTnt {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for PrimedTnt {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for PrimedTnt {}

impl Flyer {
    pub fn new(phase_x: u8, phase_z: u8, rng_state: u64, push_limit: u64) -> Result<Self, Error> {
        if phase_x > 15 || phase_z > 15 {
            return Err(invalid("X/Z phases must be 0..15"));
        }
        Ok(Self {
            phase_x,
            phase_z,
            rng_state,
            push_limit,
            columns: BTreeMap::new(),
            piston_blocks: BTreeMap::new(),
            containers: BTreeMap::new(),
            primed_tnt: Vec::new(),
            occupied: 0,
        })
    }

    pub fn with_defaults() -> Self {
        Self::new(0, 0, 0, 12).expect("valid defaults")
    }

    /// Advance the single stored SplitMix64 state and return its next output.
    pub fn next_random_u64(&mut self) -> u64 {
        self.rng_state = self.rng_state.wrapping_add(0x9e3779b97f4a7c15);
        let mut value = self.rng_state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
        value ^ (value >> 31)
    }

    pub fn columns(&self) -> &BTreeMap<(i64, i64), ChunkColumn> {
        &self.columns
    }

    pub fn occupied_count(&self) -> usize {
        self.occupied
    }

    pub fn container_state(&self, pos: Coord) -> ContainerState {
        self.containers.get(&pos).copied().unwrap_or_default()
    }

    pub fn container_states(&self) -> &BTreeMap<Coord, ContainerState> {
        &self.containers
    }

    pub fn set_container_state(&mut self, pos: Coord, state: ContainerState) -> Result<(), Error> {
        let kind = self
            .get(pos)
            .map(Block::kind)
            .filter(|kind| matches!(kind, Kind::Hopper | Kind::Chest | Kind::Dispenser))
            .ok_or_else(|| invalid("coordinate must contain a container"))?;
        if state.tnt_count > container_capacity(kind)
            || state.cooldown > 8
            || (state.cooldown > 0 && kind != Kind::Hopper)
            || (state.powered && kind != Kind::Dispenser)
        {
            return Err(invalid("invalid container state"));
        }
        if state == ContainerState::default() {
            self.containers.remove(&pos);
        } else {
            self.containers.insert(pos, state);
        }
        Ok(())
    }

    pub fn primed_tnt(&self) -> &[PrimedTnt] {
        &self.primed_tnt
    }

    pub fn add_primed_tnt(&mut self, mut entity: PrimedTnt) -> Result<(), Error> {
        if !(1..=TNT_FUSE_TICKS).contains(&entity.fuse) {
            return Err(invalid("TNT fuse must be 1..40 ticks"));
        }
        let offsets = [entity.x_offset, entity.y_offset, entity.z_offset];
        let velocities = [entity.vx, entity.vy, entity.vz];
        if offsets.iter().any(|v| !(0.0..1.0).contains(v))
            || velocities
                .iter()
                .any(|v| !(-MAX_TNT_SPEED..=MAX_TNT_SPEED).contains(v))
        {
            return Err(invalid("invalid TNT offset or velocity"));
        }
        // Turn -0.0 into 0.0 so every reader agrees on the entity order.
        entity.y_offset += 0.0;
        entity.vy += 0.0;
        entity.x_offset += 0.0;
        entity.z_offset += 0.0;
        entity.vx += 0.0;
        entity.vz += 0.0;
        self.primed_tnt.push(entity);
        self.primed_tnt.sort_unstable();
        Ok(())
    }

    fn address(pos: Coord) -> ((i64, i64), i64, usize) {
        let column = (pos.x.div_euclid(16), pos.z.div_euclid(16));
        let section_y = pos.y.div_euclid(16);
        let index = ((pos.y.rem_euclid(16) as usize) << 8)
            | ((pos.z.rem_euclid(16) as usize) << 4)
            | (pos.x.rem_euclid(16) as usize);
        (column, section_y, index)
    }

    pub fn get(&self, pos: Coord) -> Option<Block> {
        let (column, section_y, index) = Self::address(pos);
        self.columns
            .get(&column)?
            .sections
            .get(&section_y)?
            .get(index)
    }

    pub fn set(&mut self, pos: Coord, block: Block) -> Option<Block> {
        let (column, section_y, index) = Self::address(pos);
        let section = self
            .columns
            .entry(column)
            .or_default()
            .sections
            .entry(section_y)
            .or_insert_with(Section::new);
        let old = section.put(index, block.cell());
        if old.is_none() {
            self.occupied += 1;
        }
        if block.kind() != Kind::Piston {
            self.piston_blocks.remove(&pos);
        }
        if !matches!(block.kind(), Kind::Hopper | Kind::Chest | Kind::Dispenser) {
            self.containers.remove(&pos);
        } else if old
            .is_none_or(|old| !matches!(old.kind(), Kind::Hopper | Kind::Chest | Kind::Dispenser))
        {
            self.containers.remove(&pos);
        }
        old
    }

    pub fn remove(&mut self, pos: Coord) -> Option<Block> {
        self.piston_blocks.remove(&pos);
        self.containers.remove(&pos);
        let (column, section_y, index) = Self::address(pos);
        let chunk = self.columns.get_mut(&column)?;
        let section = chunk.sections.get_mut(&section_y)?;
        let old = section.put(index, 0);
        let empty_section = section.occupied == 0;
        if empty_section {
            chunk.sections.remove(&section_y);
        }
        let empty_column = chunk.sections.is_empty();
        if empty_column {
            self.columns.remove(&column);
        }
        if old.is_some() {
            self.occupied -= 1;
        }
        old
    }

    pub fn set_piston_blocks(&mut self, owner: Coord, mut blocks: Vec<Coord>) -> Result<(), Error> {
        if self.get(owner).map(Block::kind) != Some(Kind::Piston) {
            return Err(invalid("owner coordinate must contain a piston"));
        }
        if (blocks.len() as u64) > self.push_limit {
            return Err(invalid("piston list exceeds push limit"));
        }
        blocks.sort();
        if blocks.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(invalid("piston list contains duplicate coordinates"));
        }
        if blocks.is_empty() {
            self.piston_blocks.remove(&owner);
        } else {
            self.piston_blocks.insert(owner, blocks);
        }
        Ok(())
    }

    pub fn piston_blocks(&self, owner: Coord) -> &[Coord] {
        self.piston_blocks
            .get(&owner)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn blocks(&self) -> Vec<(Coord, Block)> {
        let mut result = Vec::with_capacity(self.occupied);
        for (&(cx, cz), chunk) in &self.columns {
            for (&sy, section) in &chunk.sections {
                for (index, &cell) in section.cells.iter().enumerate() {
                    if cell == 0 {
                        continue;
                    }
                    result.push((
                        Coord::new(
                            cx * 16 + (index & 15) as i64,
                            sy * 16 + (index >> 8) as i64,
                            cz * 16 + ((index >> 4) & 15) as i64,
                        ),
                        Block(cell),
                    ));
                }
            }
        }
        result
    }

    /// Translation applied when writing the canonical nonnegative disk form.
    /// Browser snapshots retain the inverse separately to keep world motion
    /// visually continuous across 16-block normalization boundaries.
    pub(crate) fn normalization_shift(&self) -> (i128, i128, i128) {
        let mut minimum: Option<Coord> = None;
        let mut include = |pos: Coord| {
            minimum = Some(match minimum {
                None => pos,
                Some(old) => Coord::new(old.x.min(pos.x), old.y.min(pos.y), old.z.min(pos.z)),
            });
        };
        for (pos, _) in self.blocks() {
            include(pos);
        }
        for (&owner, members) in &self.piston_blocks {
            include(owner);
            for &member in members {
                include(member);
            }
        }
        for entity in &self.primed_tnt {
            include(entity.position);
            for entity in &self.primed_tnt {
                include(entity.position);
            }
        }
        let minimum = minimum.unwrap_or(Coord::new(0, 0, 0));
        (
            -((minimum.x as i128).div_euclid(16) * 16),
            -(minimum.y as i128),
            -((minimum.z as i128).div_euclid(16) * 16),
        )
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        let blocks = self.blocks();
        let (shift_x, shift_y, shift_z) = self.normalization_shift();
        let normalize = |pos: Coord| -> Result<DiskCoord, Error> {
            let converted = |value: i64, shift: i128| -> Result<u64, Error> {
                let shifted = value as i128 + shift;
                let result = i64::try_from(shifted)
                    .map_err(|_| invalid("normalized coordinate exceeds Rust coordinate range"))?;
                u64::try_from(result).map_err(|_| invalid("negative normalized coordinate"))
            };
            Ok(DiskCoord {
                x: converted(pos.x, shift_x)?,
                y: converted(pos.y, shift_y)?,
                z: converted(pos.z, shift_z)?,
            })
        };
        let starting = blocks.iter().any(|(_, block)| block.starting());
        let timed = blocks
            .iter()
            .any(|(_, block)| block.held() || block.pending());
        let mut sections: BTreeMap<(u64, u64, u64), Vec<(u16, u16)>> = BTreeMap::new();
        for (pos, block) in blocks {
            let pos = normalize(pos)?;
            let key = (pos.x / 16, pos.z / 16, pos.y / 16);
            let index = (((pos.y & 15) << 8) | ((pos.z & 15) << 4) | (pos.x & 15)) as u16;
            sections.entry(key).or_default().push((index, block.cell()));
        }
        let mut output = Vec::new();
        output.extend_from_slice(MAGIC);
        let motion = self
            .primed_tnt
            .iter()
            .any(|entity| entity.y_offset != 0.0 || entity.vy != 0.0);
        let drift = self.primed_tnt.iter().any(|entity| {
            entity.x_offset != 0.5
                || entity.z_offset != 0.5
                || entity.vx != 0.0
                || entity.vz != 0.0
                || entity.vy > 0.0
        });
        let version = if timed {
            OBSERVER_VERSION
        } else if starting {
            START_VERSION
        } else if drift {
            DRIFT_VERSION
        } else if motion {
            MOTION_VERSION
        } else {
            VERSION
        };
        output.extend_from_slice(&version.to_le_bytes());
        output.extend_from_slice(&[self.phase_x, self.phase_z]);
        output.extend_from_slice(&self.rng_state.to_le_bytes());
        write_varint(&mut output, self.push_limit);
        write_varint(&mut output, sections.len() as u64);
        for ((cx, cz, sy), mut records) in sections {
            write_varint(&mut output, cx);
            write_varint(&mut output, cz);
            write_varint(&mut output, sy);
            records.sort_unstable_by_key(|record| record.0);
            write_varint(&mut output, records.len() as u64);
            for (index, cell) in records {
                output.extend_from_slice(&index.to_le_bytes());
                output.extend_from_slice(&cell.to_le_bytes());
            }
        }
        write_varint(&mut output, self.piston_blocks.len() as u64);
        let mut lists = Vec::with_capacity(self.piston_blocks.len());
        for (&owner, members) in &self.piston_blocks {
            if self.get(owner).map(Block::kind) != Some(Kind::Piston) {
                return Err(invalid("piston list owner has no piston"));
            }
            if members.is_empty() || (members.len() as u64) > self.push_limit {
                return Err(invalid("invalid piston list length"));
            }
            let owner = normalize(owner)?;
            let mut members: Vec<DiskCoord> = members
                .iter()
                .map(|&p| normalize(p))
                .collect::<Result<_, _>>()?;
            members.sort();
            if members.windows(2).any(|pair| pair[0] == pair[1]) {
                return Err(invalid("duplicate piston list member"));
            }
            lists.push((owner, members));
        }
        lists.sort_by_key(|entry| entry.0);
        for (owner, members) in lists {
            owner.write(&mut output);
            write_varint(&mut output, members.len() as u64);
            for member in members {
                member.write(&mut output);
            }
        }
        write_varint(&mut output, self.containers.len() as u64);
        for (&pos, &state) in &self.containers {
            let kind = self
                .get(pos)
                .map(Block::kind)
                .filter(|kind| matches!(kind, Kind::Hopper | Kind::Chest | Kind::Dispenser))
                .ok_or_else(|| invalid("container state has no container block"))?;
            if state.tnt_count > container_capacity(kind)
                || state.cooldown > 8
                || (state.cooldown > 0 && kind != Kind::Hopper)
                || (state.powered && kind != Kind::Dispenser)
                || state == ContainerState::default()
            {
                return Err(invalid("invalid container state"));
            }
            normalize(pos)?.write(&mut output);
            write_varint(&mut output, state.tnt_count as u64);
            output.push(state.cooldown);
            output.push(state.powered as u8);
        }
        let mut entities = self.primed_tnt.clone();
        entities.sort_unstable();
        write_varint(&mut output, entities.len() as u64);
        for entity in entities {
            if !(1..=TNT_FUSE_TICKS).contains(&entity.fuse) {
                return Err(invalid("TNT fuse must be 1..40 ticks"));
            }
            normalize(entity.position)?.write(&mut output);
            output.push(entity.fuse);
            if version >= MOTION_VERSION {
                output.extend_from_slice(&entity.y_offset.to_le_bytes());
                output.extend_from_slice(&entity.vy.to_le_bytes());
            }
            if version >= DRIFT_VERSION {
                for value in [entity.x_offset, entity.z_offset, entity.vx, entity.vz] {
                    output.extend_from_slice(&value.to_le_bytes());
                }
            }
        }
        Ok(output)
    }

    pub fn from_bytes(raw: &[u8]) -> Result<Self, Error> {
        let mut reader = Reader::new(raw);
        if reader.take(4)? != MAGIC {
            return Err(invalid("invalid magic"));
        }
        let version = reader.u16()?;
        if !matches!(
            version,
            1 | VERSION | MOTION_VERSION | DRIFT_VERSION | START_VERSION | OBSERVER_VERSION
        ) {
            return Err(invalid(format!("unsupported version {version}")));
        }
        let phase_x = reader.byte()?;
        let phase_z = reader.byte()?;
        let rng_state = reader.u64()?;
        let push_limit = reader.varint()?;
        let mut flyer = Self::new(phase_x, phase_z, rng_state, push_limit)?;
        let section_count = reader.varint()?;
        let mut previous_key = None;
        for _ in 0..section_count {
            let cx = reader.varint()?;
            let cz = reader.varint()?;
            let sy = reader.varint()?;
            let key = (cx, cz, sy);
            if previous_key.is_some_and(|old| key <= old) {
                return Err(invalid("subchunks are not strictly sorted"));
            }
            previous_key = Some(key);
            let count = reader.varint()?;
            if !(1..=4096).contains(&count) {
                return Err(invalid("invalid occupied count"));
            }
            let mut previous_index = None;
            for _ in 0..count {
                let index = reader.u16()?;
                let cell = reader.u16()?;
                if index >= 4096 || previous_index.is_some_and(|old| index <= old) {
                    return Err(invalid("invalid or unsorted local index"));
                }
                previous_index = Some(index);
                let coordinate = DiskCoord {
                    x: cx
                        .checked_mul(16)
                        .and_then(|v| v.checked_add((index & 15) as u64))
                        .ok_or_else(|| invalid("X coordinate overflow"))?,
                    y: sy
                        .checked_mul(16)
                        .and_then(|v| v.checked_add((index >> 8) as u64))
                        .ok_or_else(|| invalid("Y coordinate overflow"))?,
                    z: cz
                        .checked_mul(16)
                        .and_then(|v| v.checked_add(((index >> 4) & 15) as u64))
                        .ok_or_else(|| invalid("Z coordinate overflow"))?,
                }
                .to_coord()?;
                let block = Block::from_cell(cell)?;
                if version == 1 && (block.kind() as u16) > Kind::PistonArm as u16 {
                    return Err(invalid("version 1 contains an unknown block kind"));
                }
                if version < START_VERSION && block.starting() {
                    return Err(invalid("pending piston starts need version 5"));
                }
                if version < OBSERVER_VERSION && (block.held() || block.pending()) {
                    return Err(invalid("observer timing bits need version 6"));
                }
                flyer.set(coordinate, block);
            }
        }
        let list_count = reader.varint()?;
        let mut previous_owner = None;
        for _ in 0..list_count {
            let disk_owner = DiskCoord::from_reader(&mut reader)?;
            if previous_owner.is_some_and(|old| disk_owner <= old) {
                return Err(invalid("piston lists are not strictly sorted"));
            }
            previous_owner = Some(disk_owner);
            let owner = disk_owner.to_coord()?;
            let count = reader.varint()?;
            if count == 0 || count > push_limit {
                return Err(invalid("invalid piston list length"));
            }
            let count = usize::try_from(count).map_err(|_| invalid("piston list too large"))?;
            if count > (raw.len() - reader.offset) / 3 {
                return Err(invalid("truncated piston list"));
            }
            let mut members = Vec::with_capacity(count);
            let mut previous_member = None;
            for _ in 0..count {
                let disk_member = DiskCoord::from_reader(&mut reader)?;
                if previous_member.is_some_and(|old| disk_member <= old) {
                    return Err(invalid("piston members are not strictly sorted"));
                }
                previous_member = Some(disk_member);
                members.push(disk_member.to_coord()?);
            }
            flyer.set_piston_blocks(owner, members)?;
        }
        if version >= 2 {
            let container_count = reader.varint()?;
            let mut previous_pos = None;
            for _ in 0..container_count {
                let disk_pos = DiskCoord::from_reader(&mut reader)?;
                if previous_pos.is_some_and(|old| disk_pos <= old) {
                    return Err(invalid("container states are not strictly sorted"));
                }
                previous_pos = Some(disk_pos);
                let pos = disk_pos.to_coord()?;
                let count = reader.varint()?;
                let cooldown = reader.byte()?;
                let powered = reader.byte()?;
                if powered > 1 {
                    return Err(invalid("invalid container state"));
                }
                let tnt_count =
                    u16::try_from(count).map_err(|_| invalid("TNT count exceeds u16"))?;
                flyer.set_container_state(
                    pos,
                    ContainerState {
                        tnt_count,
                        cooldown,
                        powered: powered != 0,
                    },
                )?;
                if flyer.container_state(pos) == ContainerState::default() {
                    return Err(invalid("empty default container state must be omitted"));
                }
            }
            let entity_count = reader.varint()?;
            let entity_count = usize::try_from(entity_count)
                .map_err(|_| invalid("too many primed TNT entities"))?;
            if entity_count > raw.len().saturating_sub(reader.offset) / 4 {
                return Err(invalid("truncated primed TNT list"));
            }
            let mut previous_entity = None;
            for _ in 0..entity_count {
                let mut entity = PrimedTnt::new(
                    DiskCoord::from_reader(&mut reader)?.to_coord()?,
                    reader.byte()?,
                );
                if version >= MOTION_VERSION {
                    entity.y_offset = f64::from_bits(reader.u64()?);
                    entity.vy = f64::from_bits(reader.u64()?);
                }
                if version == MOTION_VERSION && entity.vy > 0.0 {
                    return Err(invalid("invalid TNT offset or velocity"));
                }
                if version >= DRIFT_VERSION {
                    entity.x_offset = f64::from_bits(reader.u64()?);
                    entity.z_offset = f64::from_bits(reader.u64()?);
                    entity.vx = f64::from_bits(reader.u64()?);
                    entity.vz = f64::from_bits(reader.u64()?);
                }
                if previous_entity.is_some_and(|old| entity < old) {
                    return Err(invalid("primed TNT entities are not sorted"));
                }
                previous_entity = Some(entity);
                // Older writers used an 80-step fuse.
                if entity.fuse <= LEGACY_TNT_FUSE_TICKS {
                    entity.fuse = entity.fuse.min(TNT_FUSE_TICKS);
                }
                flyer.add_primed_tnt(entity)?;
            }
        }
        if reader.offset != raw.len() {
            return Err(invalid("trailing bytes"));
        }
        Ok(flyer)
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), Error> {
        fs::write(path, self.to_bytes()?)?;
        Ok(())
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::from_bytes(&fs::read(path)?)
    }
}

fn write_varint(output: &mut Vec<u8>, mut value: u64) {
    while value >= 128 {
        output.push((value as u8 & 127) | 128);
        value >>= 7;
    }
    output.push(value as u8);
}

struct Reader<'a> {
    raw: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(raw: &'a [u8]) -> Self {
        Self { raw, offset: 0 }
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], Error> {
        let end = self
            .offset
            .checked_add(length)
            .ok_or_else(|| invalid("file offset overflow"))?;
        if end > self.raw.len() {
            return Err(invalid("truncated file"));
        }
        let result = &self.raw[self.offset..end];
        self.offset = end;
        Ok(result)
    }

    fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn varint(&mut self) -> Result<u64, Error> {
        let mut value = 0u64;
        for index in 0..10 {
            let byte = self.byte()?;
            if index == 9 && byte > 1 {
                return Err(invalid("variable integer exceeds u64"));
            }
            value |= ((byte & 127) as u64) << (7 * index);
            if byte & 128 == 0 {
                if index > 0 && byte == 0 {
                    return Err(invalid("overlong variable integer"));
                }
                return Ok(value);
            }
        }
        Err(invalid("overlong variable integer"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_coords_and_shared_references_round_trip() {
        let mut flyer = Flyer::new(7, 11, 42, 12).unwrap();
        let p1 = Coord::new(-17, -3, 0);
        let p2 = Coord::new(18, -3, 0);
        let shared = Coord::new(-16, -2, 0);
        flyer.set(p1, Block::piston(0, true, true, 3, true).unwrap());
        flyer.set(p2, Block::piston(5, false, false, 0, false).unwrap());
        flyer.set(shared, Block::plain(Kind::PistonArm, true).unwrap());
        flyer.set_piston_blocks(p1, vec![shared]).unwrap();
        flyer.set_piston_blocks(p2, vec![shared]).unwrap();
        let encoded = flyer.to_bytes().unwrap();
        let loaded = Flyer::from_bytes(&encoded).unwrap();
        assert_eq!(encoded, loaded.to_bytes().unwrap());
        assert_eq!(loaded.occupied_count(), 3);
        assert_eq!(loaded.phase_x, 7);
        assert_eq!(loaded.phase_z, 11);
        assert_eq!(loaded.rng_state, 42);
        assert_eq!(loaded.piston_blocks(Coord::new(15, 0, 0)).len(), 1);
    }

    #[test]
    fn moving_bit_is_available_on_every_kind() {
        for kind in [
            Kind::Slime,
            Kind::Honey,
            Kind::SmoothStone,
            Kind::Glass,
            Kind::GlazedTerracotta,
            Kind::RedstoneBlock,
            Kind::PistonArm,
        ] {
            let block = Block::plain(kind, true).unwrap();
            assert_eq!(Block::from_cell(block.cell()).unwrap(), block);
        }
        assert!(Block::observer(0, false, true).unwrap().moving());
        assert!(Block::rod(0, true).unwrap().moving());
        assert!(Block::piston(0, false, false, 0, true).unwrap().moving());
    }

    #[test]
    fn splitmix_state_is_resumable() {
        let mut flyer = Flyer::with_defaults();
        assert_eq!(flyer.next_random_u64(), 0xe220a8397b1dcdaf);
        let resumed = Flyer::from_bytes(&flyer.to_bytes().unwrap()).unwrap();
        let mut original = flyer;
        let mut resumed = resumed;
        assert_eq!(original.next_random_u64(), resumed.next_random_u64());
    }

    #[test]
    fn containers_and_primed_tnt_round_trip() {
        let mut flyer = Flyer::with_defaults();
        let hopper = Coord::new(-1, 0, 0);
        flyer.set(hopper, Block::hopper(5, false).unwrap());
        flyer
            .set_container_state(
                hopper,
                ContainerState {
                    tnt_count: 64,
                    cooldown: 7,
                    powered: false,
                },
            )
            .unwrap();
        flyer
            .add_primed_tnt(PrimedTnt::new(Coord::new(0, 4, 2), 39))
            .unwrap();
        let encoded = flyer.to_bytes().unwrap();
        let loaded = Flyer::from_bytes(&encoded).unwrap();
        assert_eq!(loaded.to_bytes().unwrap(), encoded);
        assert_eq!(
            loaded.container_state(Coord::new(15, 0, 0)),
            ContainerState {
                tnt_count: 64,
                cooldown: 7,
                powered: false,
            }
        );
        assert_eq!(
            loaded.primed_tnt(),
            &[PrimedTnt::new(Coord::new(16, 4, 2), 39)]
        );
    }

    #[test]
    fn legacy_fuses_are_capped_at_four_seconds() {
        let mut flyer = Flyer::with_defaults();
        flyer
            .add_primed_tnt(PrimedTnt::new(Coord::new(0, 0, 0), 1))
            .unwrap();
        let mut bytes = flyer.to_bytes().unwrap();
        for (stored, loaded) in [(39, 39), (41, 40), (80, 40)] {
            *bytes.last_mut().unwrap() = stored;
            let flyer = Flyer::from_bytes(&bytes).unwrap();
            assert_eq!(flyer.primed_tnt()[0].fuse, loaded);
        }
        *bytes.last_mut().unwrap() = 81;
        assert!(Flyer::from_bytes(&bytes).is_err());
    }

    #[test]
    fn pending_piston_start_is_saved_as_version_five() {
        let mut flyer = Flyer::with_defaults();
        let pending = Block::piston(0, false, false, 0, false)
            .unwrap()
            .with_starting(true);
        flyer.set(Coord::new(0, 0, 0), pending);
        let mut bytes = flyer.to_bytes().unwrap();
        assert_eq!(&bytes[4..6], &START_VERSION.to_le_bytes());
        let loaded = Flyer::from_bytes(&bytes).unwrap();
        assert_eq!(loaded.get(Coord::new(0, 0, 0)), Some(pending));
        bytes[4..6].copy_from_slice(&DRIFT_VERSION.to_le_bytes());
        assert!(Flyer::from_bytes(&bytes).is_err());
    }

    #[test]
    fn version_one_files_remain_readable() {
        let mut legacy = Flyer::with_defaults().to_bytes().unwrap();
        legacy.truncate(legacy.len() - 2);
        legacy[4..6].copy_from_slice(&1u16.to_le_bytes());
        let loaded = Flyer::from_bytes(&legacy).unwrap();
        assert_eq!(loaded.occupied_count(), 0);
        assert_eq!(&loaded.to_bytes().unwrap()[4..6], &VERSION.to_le_bytes());
    }
}
