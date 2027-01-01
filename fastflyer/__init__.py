"""Editing and versioned disk storage for Bedrock flying machines."""

from __future__ import annotations

from collections import Counter
from dataclasses import dataclass, replace
from enum import IntEnum
from functools import wraps
from hashlib import sha256
import json
from pathlib import Path
import struct
from typing import Callable, Iterable, Iterator, NamedTuple

Coord = tuple[int, int, int]
MAGIC = b"FFLY"
VERSION = 2
# Written only when primed TNT has a nonzero y_offset or vy.
_MOTION_VERSION = 3
# Written only when primed TNT moves upward or horizontally, or is off centre.
_DRIFT_VERSION = 4
# Written only when some piston has a pending start. Laid out as version 4.
_START_VERSION = 5
# Written only when some observer has bedrock20 timing. Laid out as version 4.
_OBSERVER_VERSION = 6
U64_MAX = (1 << 64) - 1
I64_MAX = (1 << 63) - 1


class FormatError(ValueError):
    """A flyer file is malformed or uses unsupported data."""


class Kind(IntEnum):
    AIR = 0
    SLIME = 1
    HONEY = 2
    SMOOTH_STONE = 3
    GLASS = 4
    GLAZED_TERRACOTTA = 5
    REDSTONE_BLOCK = 6
    OBSERVER = 7
    ROD = 8
    PISTON = 9
    PISTON_ARM = 10
    HOPPER = 11
    CHEST = 12
    DISPENSER = 13


DIRECTIONS = ((1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, -1, 0), (0, 0, 1), (0, 0, -1))
CONTAINER_CAPACITY = {
    Kind.HOPPER: 5 * 64,
    Kind.CHEST: 27 * 64,
    Kind.DISPENSER: 9 * 64,
}
TNT_FUSE_TICKS = 40  # 4 seconds at 10 simulator steps per second
_LEGACY_TNT_FUSE_TICKS = 80
_MAX_TNT_SPEED = 2.0


class PrimedTnt(NamedTuple):
    """Centred at position[0] + x_offset and position[2] + z_offset, bottom at
    position[1] + y_offset. Velocities are per game tick."""
    position: Coord
    fuse: int
    y_offset: float = 0.0
    vy: float = 0.0
    x_offset: float = 0.5
    z_offset: float = 0.5
    vx: float = 0.0
    vz: float = 0.0


def _valid_motion(entity: PrimedTnt) -> bool:
    return (all(0 <= v < 1 for v in (entity.x_offset, entity.y_offset, entity.z_offset))
            and all(abs(v) <= _MAX_TNT_SPEED for v in (entity.vx, entity.vy, entity.vz)))


def _has_drift(entities: Iterable[PrimedTnt]) -> bool:
    return any(e.x_offset != 0.5 or e.z_offset != 0.5 or e.vx or e.vz or e.vy > 0
               for e in entities)


def _has_motion(entities: Iterable[PrimedTnt]) -> bool:
    return any(entity.y_offset or entity.vy for entity in entities)


def _version(entities: Iterable[PrimedTnt], blocks: Iterable[Block]) -> int:
    blocks = list(blocks)
    if any(block.held or block.pending or block.queued for block in blocks):
        return _OBSERVER_VERSION
    if any(block.starting for block in blocks):
        return _START_VERSION
    if _has_drift(entities):
        return _DRIFT_VERSION
    return _MOTION_VERSION if _has_motion(entities) else VERSION


@dataclass(frozen=True, slots=True)
class Block:
    kind: Kind
    moving: bool = False
    direction: int = 0
    powered: bool = False
    sticky: bool = False
    angry: bool = False
    state: int = 0
    starting: bool = False
    # Observer bedrock20 timing: in its second lit game tick; lights at the next
    # P-tick; detected on a C-tick, becomes pending at the next P-tick.
    held: bool = False
    pending: bool = False
    queued: bool = False

    def __post_init__(self) -> None:
        kind = Kind(self.kind)
        object.__setattr__(self, "kind", kind)
        if any(type(value) is not bool for value in
               (self.moving, self.powered, self.sticky, self.angry, self.starting,
                self.held, self.pending, self.queued)):
            raise ValueError("block flags must be booleans")
        if kind != Kind.OBSERVER and (self.held or self.pending or self.queued):
            raise ValueError("only observers have held, pending, or queued state")
        if self.held and not self.powered:
            raise ValueError("a held observer must be powered")
        if type(self.direction) is not int or type(self.state) is not int:
            raise ValueError("direction and state must be integers")
        if kind == Kind.AIR:
            raise ValueError("air is represented by an absent cell")
        if not 0 <= self.direction <= 5:
            raise ValueError("direction must be 0..5")
        if not 0 <= self.state <= 3:
            raise ValueError("piston state must be 0..3")
        if kind not in (Kind.OBSERVER, Kind.ROD, Kind.PISTON,
                        Kind.HOPPER, Kind.DISPENSER) and self.direction:
            raise ValueError("this block has no direction")
        if kind != Kind.OBSERVER and self.powered:
            raise ValueError("only observers have powered state")
        if kind != Kind.PISTON and (self.sticky or self.angry or self.state or self.starting):
            raise ValueError("only pistons have sticky, angry, state, or starting fields")

    @classmethod
    def observer(cls, direction: int, powered: bool = False, moving: bool = False,
                 held: bool = False, pending: bool = False,
                 queued: bool = False) -> Block:
        return cls(Kind.OBSERVER, moving=moving, direction=direction, powered=powered,
                   held=held, pending=pending, queued=queued)

    @classmethod
    def rod(cls, direction: int, moving: bool = False) -> Block:
        return cls(Kind.ROD, moving=moving, direction=direction)

    @classmethod
    def piston(cls, direction: int, sticky: bool = False, angry: bool = False,
               state: int = 0, moving: bool = False, starting: bool = False) -> Block:
        return cls(Kind.PISTON, moving=moving, direction=direction,
                   sticky=sticky, angry=angry, state=state, starting=starting)

    @classmethod
    def hopper(cls, direction: int, moving: bool = False) -> Block:
        return cls(Kind.HOPPER, moving=moving, direction=direction)

    @classmethod
    def dispenser(cls, direction: int, moving: bool = False) -> Block:
        return cls(Kind.DISPENSER, moving=moving, direction=direction)

    def encode(self) -> int:
        cell = int(self.kind) | (int(self.moving) << 4)
        cell |= self.direction << 5
        if self.kind == Kind.OBSERVER:
            cell |= int(self.powered) << 8
            cell |= int(self.held) << 9
            cell |= int(self.pending) << 10
            cell |= int(self.queued) << 11
        if self.kind == Kind.PISTON:
            cell |= int(self.sticky) << 8
            cell |= int(self.angry) << 9
            cell |= self.state << 10
            cell |= int(self.starting) << 12
        return cell

    @classmethod
    def decode(cls, cell: int) -> Block:
        try:
            kind = Kind(cell & 15)
        except ValueError as exc:
            raise FormatError(f"unknown block kind: {cell & 15}") from exc
        if kind == Kind.AIR or cell & 0xE000:
            raise FormatError("air record or nonzero reserved cell bits")
        starting = bool(cell & 4096)
        if starting and kind != Kind.PISTON:
            raise FormatError("only pistons can have a pending start")
        moving = bool(cell & 16)
        direction = (cell >> 5) & 7
        bit8 = bool(cell & 256)
        angry = bool(cell & 512)
        state = (cell >> 10) & 3
        try:
            if kind == Kind.OBSERVER:
                return cls.observer(direction, bit8, moving, angry,
                                    bool(state & 1), bool(state & 2))
            if kind == Kind.ROD:
                if bit8 or angry or state:
                    raise FormatError("rod has unsupported state bits")
                return cls.rod(direction, moving)
            if kind == Kind.PISTON:
                return cls.piston(direction, bit8, angry, state, moving, starting)
            if kind in (Kind.HOPPER, Kind.DISPENSER):
                if bit8 or angry or state:
                    raise FormatError("container has unsupported state bits")
                return (cls.hopper(direction, moving) if kind == Kind.HOPPER
                        else cls.dispenser(direction, moving))
            if direction or bit8 or angry or state:
                raise FormatError("plain block has unsupported state bits")
            return cls(kind, moving=moving)
        except ValueError as exc:
            raise FormatError(str(exc)) from exc


def _coord(value: Iterable[int]) -> Coord:
    parts = tuple(value)
    if len(parts) != 3 or any(type(v) is not int for v in parts):
        raise ValueError("coordinate must contain three integers")
    return parts  # type: ignore[return-value]


def _counted(method: Callable) -> Callable:
    @wraps(method)
    def wrapper(self: Flyer, *args, **kwargs):
        outer = self._call_depth == 0
        self._call_depth += 1
        try:
            result = method(self, *args, **kwargs)
        except Exception:
            if outer:
                self._failed_calls[method.__name__] += 1
            raise
        else:
            if outer:
                self._successful_calls[method.__name__] += 1
            return result
        finally:
            self._call_depth -= 1
    return wrapper


class Flyer:
    """Mutable sparse editor. Negative coordinates are valid until serialization."""

    def __init__(self, phase_x: int = 0, phase_z: int = 0,
                 rng_state: int = 0, push_limit: int = 12):
        if any(type(value) is not int for value in
               (phase_x, phase_z, rng_state, push_limit)):
            raise ValueError("phases, RNG state, and push limit must be integers")
        if not 0 <= phase_x < 16 or not 0 <= phase_z < 16:
            raise ValueError("X/Z phases must be 0..15")
        if not 0 <= rng_state <= U64_MAX:
            raise ValueError("RNG state must be a u64")
        if not 0 <= push_limit <= U64_MAX:
            raise ValueError("push limit must be a nonnegative u64")
        self.phase_x = phase_x
        self.phase_z = phase_z
        self.rng_state = rng_state
        self.push_limit = push_limit
        self._cells: dict[Coord, Block] = {}
        self._piston_blocks: dict[Coord, tuple[Coord, ...]] = {}
        self._containers: dict[Coord, tuple[int, int, bool]] = {}
        self._primed_tnt: list[PrimedTnt] = []
        self._successful_calls: Counter[str] = Counter()
        self._failed_calls: Counter[str] = Counter()
        self._call_depth = 0

    @_counted
    def next_random_u64(self) -> int:
        """Advance the stored SplitMix64 state and return its next output."""
        mask = U64_MAX
        self.rng_state = (self.rng_state + 0x9E3779B97F4A7C15) & mask
        value = self.rng_state
        value = ((value ^ (value >> 30)) * 0xBF58476D1CE4E5B9) & mask
        value = ((value ^ (value >> 27)) * 0x94D049BB133111EB) & mask
        return value ^ (value >> 31)

    @_counted
    def set(self, pos: Coord, block: Block) -> None:
        pos = _coord(pos)
        if not isinstance(block, Block):
            raise TypeError("block must be a Block")
        previous = self._cells.get(pos)
        inventory = self._containers.get(pos, (0, 0, False))
        if block.kind in CONTAINER_CAPACITY and inventory[0] > CONTAINER_CAPACITY[block.kind]:
            raise ValueError("container inventory exceeds the new block capacity")
        self._cells[pos] = block
        if block.kind != Kind.PISTON:
            self._piston_blocks.pop(pos, None)
        if block.kind not in CONTAINER_CAPACITY:
            self._containers.pop(pos, None)
        elif previous is None or previous.kind not in CONTAINER_CAPACITY:
            self._containers.pop(pos, None)
        elif inventory != (0, 0, False):
            self._containers[pos] = inventory
        else:
            self._containers.pop(pos, None)

    @_counted
    def get(self, pos: Coord) -> Block | None:
        return self._cells.get(_coord(pos))

    @_counted
    def remove(self, pos: Coord) -> Block | None:
        pos = _coord(pos)
        self._piston_blocks.pop(pos, None)
        self._containers.pop(pos, None)
        return self._cells.pop(pos, None)

    @_counted
    def set_tnt_count(self, pos: Coord, count: int) -> None:
        pos = _coord(pos)
        block = self._cells.get(pos)
        if block is None or block.kind not in CONTAINER_CAPACITY:
            raise ValueError("coordinate must contain a chest, hopper, or dispenser")
        if type(count) is not int or not 0 <= count <= CONTAINER_CAPACITY[block.kind]:
            raise ValueError("TNT count exceeds this container's capacity")
        _, cooldown, powered = self._containers.get(pos, (0, 0, False))
        state = (count, cooldown, powered)
        if state == (0, 0, False):
            self._containers.pop(pos, None)
        else:
            self._containers[pos] = state

    @_counted
    def get_tnt_count(self, pos: Coord) -> int:
        pos = _coord(pos)
        return self._containers.get(pos, (0, 0, False))[0]

    @_counted
    def add_primed_tnt(self, pos: Coord, fuse: int = TNT_FUSE_TICKS,
                       y_offset: float = 0.0, vy: float = 0.0,
                       x_offset: float = 0.5, z_offset: float = 0.5,
                       vx: float = 0.0, vz: float = 0.0) -> None:
        pos = _coord(pos)
        if type(fuse) is not int or not 1 <= fuse <= TNT_FUSE_TICKS:
            raise ValueError("TNT fuse must be 1..40 ticks")
        entity = PrimedTnt(pos, fuse, y_offset, vy, x_offset, z_offset, vx, vz)
        if not _valid_motion(entity):
            raise ValueError("invalid TNT offset or velocity")
        # Adding 0.0 turns -0.0 into 0.0, as the Rust library does.
        self._primed_tnt.append(PrimedTnt(pos, fuse, *(v + 0.0 for v in entity[2:])))

    @_counted
    def primed_tnt(self) -> list[PrimedTnt]:
        return sorted(self._primed_tnt)

    @_counted
    def set_piston_blocks(self, piston: Coord, blocks: Iterable[Coord]) -> None:
        piston = _coord(piston)
        if self._cells.get(piston, None) is None or self._cells[piston].kind != Kind.PISTON:
            raise ValueError("owner coordinate must contain a piston")
        members = tuple(_coord(pos) for pos in blocks)
        if len(members) > self.push_limit:
            raise ValueError("piston list exceeds push limit")
        if len(set(members)) != len(members):
            raise ValueError("piston list contains duplicate coordinates")
        if members:
            self._piston_blocks[piston] = tuple(sorted(members))
        else:
            self._piston_blocks.pop(piston, None)

    @_counted
    def get_piston_blocks(self, piston: Coord) -> tuple[Coord, ...]:
        return self._piston_blocks.get(_coord(piston), ())

    @_counted
    def fill_box(self, start: Coord, end: Coord, block: Block) -> None:
        a, b = _coord(start), _coord(end)
        if not isinstance(block, Block):
            raise TypeError("block must be a Block")
        for x in range(min(a[0], b[0]), max(a[0], b[0]) + 1):
            for y in range(min(a[1], b[1]), max(a[1], b[1]) + 1):
                for z in range(min(a[2], b[2]), max(a[2], b[2]) + 1):
                    self.set((x, y, z), block)

    @_counted
    def clear_region(self, start: Coord, end: Coord) -> int:
        a, b = _coord(start), _coord(end)
        selected = [pos for pos in self._cells if all(
            min(a[i], b[i]) <= pos[i] <= max(a[i], b[i]) for i in range(3))]
        for pos in selected:
            self.remove(pos)
        return len(selected)

    @_counted
    def replace(self, pos: Coord, old: Block | None, new: Block | None) -> bool:
        pos = _coord(pos)
        if self._cells.get(pos) != old:
            return False
        if new is None:
            self.remove(pos)
        else:
            self.set(pos, new)
        return True

    @_counted
    def blocks(self) -> list[tuple[Coord, Block]]:
        return sorted(self._cells.items())

    @_counted
    def blocks_of_type(self, kind: Kind) -> list[tuple[Coord, Block]]:
        kind = Kind(kind)
        return [(pos, block) for pos, block in sorted(self._cells.items()) if block.kind == kind]

    @_counted
    def neighbors(self, pos: Coord) -> list[tuple[Coord, Block]]:
        x, y, z = _coord(pos)
        result = []
        for dx, dy, dz in DIRECTIONS:
            neighbor = (x + dx, y + dy, z + dz)
            if neighbor in self._cells:
                result.append((neighbor, self._cells[neighbor]))
        return result

    @_counted
    def bounds(self) -> tuple[Coord, Coord] | None:
        if not self._cells:
            return None
        positions = self._cells
        return (tuple(min(pos[i] for pos in positions) for i in range(3)),
                tuple(max(pos[i] for pos in positions) for i in range(3)))  # type: ignore[return-value]

    @_counted
    def occupied_count(self) -> int:
        return len(self._cells)

    @_counted
    def translate(self, dx: int, dy: int, dz: int) -> None:
        delta = _coord((dx, dy, dz))
        shift = lambda p: tuple(p[i] + delta[i] for i in range(3))
        self._cells = {shift(pos): block for pos, block in self._cells.items()}
        self._piston_blocks = {shift(pos): tuple(shift(p) for p in blocks)
                               for pos, blocks in self._piston_blocks.items()}
        self._containers = {shift(pos): state for pos, state in self._containers.items()}
        self._primed_tnt = [e._replace(position=shift(e.position)) for e in self._primed_tnt]

    def _transform(self, point: Callable[[Coord], Coord],
                   direction: Callable[[int], int]) -> None:
        transformed = {}
        for pos, block in self._cells.items():
            if block.kind in (Kind.OBSERVER, Kind.ROD, Kind.PISTON,
                              Kind.HOPPER, Kind.DISPENSER):
                block = replace(block, direction=direction(block.direction))
            transformed[point(pos)] = block
        self._cells = transformed
        self._piston_blocks = {point(pos): tuple(sorted(point(p) for p in blocks))
                               for pos, blocks in self._piston_blocks.items()}
        self._containers = {point(pos): state for pos, state in self._containers.items()}
        self._primed_tnt = [e._replace(position=point(e.position)) for e in self._primed_tnt]

    @_counted
    def rotate_y(self, quarter_turns: int = 1) -> None:
        """Rotate about (0,0,0); one turn sends +X to +Z."""
        if type(quarter_turns) is not int:
            raise ValueError("quarter_turns must be an integer")
        turns = quarter_turns % 4
        direction_map = (4, 5, 2, 3, 1, 0)
        for _ in range(turns):
            self._transform(lambda p: (-p[2], p[1], p[0]),
                            lambda d: direction_map[d])

    @_counted
    def mirror(self, axis: str) -> None:
        """Reflect coordinates and facing across the named coordinate axis."""
        if axis not in ("x", "y", "z"):
            raise ValueError("axis must be x, y, or z")
        index = "xyz".index(axis)
        flipped = (1, 0, 3, 2, 5, 4)
        def point(p: Coord) -> Coord:
            values = list(p)
            values[index] = -values[index]
            return tuple(values)  # type: ignore[return-value]
        def direction(d: int) -> int:
            return flipped[d] if d // 2 == index else d
        self._transform(point, direction)

    @_counted
    def copy_region(self, start: Coord, end: Coord) -> Flyer:
        a, b = _coord(start), _coord(end)
        result = Flyer(self.phase_x, self.phase_z, self.rng_state, self.push_limit)
        result._cells = {pos: block for pos, block in self._cells.items() if all(
            min(a[i], b[i]) <= pos[i] <= max(a[i], b[i]) for i in range(3))}
        result._piston_blocks = {pos: members for pos, members in self._piston_blocks.items()
                                 if pos in result._cells}
        result._containers = {pos: state for pos, state in self._containers.items()
                              if pos in result._cells}
        result._primed_tnt = [e for e in self._primed_tnt
                              if all(min(a[i], b[i]) <= e.position[i] <= max(a[i], b[i])
                                     for i in range(3))]
        return result

    @_counted
    def paste(self, other: Flyer, offset: Coord = (0, 0, 0),
              overwrite: bool = True) -> None:
        if not isinstance(other, Flyer):
            raise TypeError("other must be a Flyer")
        dx, dy, dz = _coord(offset)
        def shift(pos: Coord) -> Coord:
            return pos[0] + dx, pos[1] + dy, pos[2] + dz
        if not overwrite and any(shift(pos) in self._cells for pos in other._cells):
            raise ValueError("paste would overwrite existing blocks")
        if any(len(members) > self.push_limit for members in other._piston_blocks.values()):
            raise ValueError("pasted piston list exceeds destination push limit")
        for pos, state in other._containers.items():
            kind = other._cells[pos].kind
            if state[0] > CONTAINER_CAPACITY[kind]:
                raise ValueError("pasted inventory exceeds destination container capacity")
        # Snapshot first so pasting a flyer into itself works.
        cells = [(shift(pos), block) for pos, block in other._cells.items()]
        extras = [(shift(pos), tuple(shift(p) for p in members))
                  for pos, members in other._piston_blocks.items()]
        containers = [(shift(pos), state) for pos, state in other._containers.items()]
        entities = [e._replace(position=shift(e.position)) for e in other._primed_tnt]
        for pos, _ in cells:
            if pos in self._cells:
                self._containers.pop(pos, None)
        for pos, block in cells:
            self.set(pos, block)
        for pos, state in containers:
            self._containers[pos] = state
        for pos, members in extras:
            self.set_piston_blocks(pos, members)
        self._primed_tnt.extend(entities)

    @_counted
    def diff(self, other: Flyer) -> dict[str, list[Coord]]:
        if not isinstance(other, Flyer):
            raise TypeError("other must be a Flyer")
        before, after = set(self._cells), set(other._cells)
        common = before & after
        changed = {pos for pos in common if self._cells[pos] != other._cells[pos]
                   or self._piston_blocks.get(pos, ()) != other._piston_blocks.get(pos, ())
                   or self._containers.get(pos, (0, 0, False))
                   != other._containers.get(pos, (0, 0, False))}
        entities_before = Counter(self._primed_tnt)
        entities_after = Counter(other._primed_tnt)
        entity_positions = {e.position for e in entities_before.keys() | entities_after.keys()}
        for pos in entity_positions:
            before = Counter({e: count for e, count in entities_before.items()
                              if e.position == pos})
            after = Counter({e: count for e, count in entities_after.items()
                             if e.position == pos})
            if before != after:
                changed.add(pos)
        return {"added": sorted(after - before), "removed": sorted(before - after),
                "changed": sorted(changed)}

    def _normalized(self) -> tuple[
            dict[Coord, Block], dict[Coord, tuple[Coord, ...]],
            dict[Coord, tuple[int, int, bool]], list[PrimedTnt]]:
        coords = list(self._cells)
        coords.extend(self._containers)
        coords.extend(e.position for e in self._primed_tnt)
        for owner, members in self._piston_blocks.items():
            coords.append(owner)
            coords.extend(members)
        if not coords:
            return {}, {}, {}, []
        mins = [min(pos[i] for pos in coords) for i in range(3)]
        shifts = (-(mins[0] // 16) * 16, -mins[1], -(mins[2] // 16) * 16)
        def move(pos: Coord) -> Coord:
            result = tuple(pos[i] + shifts[i] for i in range(3))
            if any(v < 0 or v > I64_MAX for v in result):
                raise ValueError("normalized coordinate exceeds shared Rust coordinate range")
            return result  # type: ignore[return-value]
        cells = {move(pos): block for pos, block in self._cells.items()}
        extras = {move(pos): tuple(sorted(move(member) for member in members))
                  for pos, members in self._piston_blocks.items()}
        containers = {move(pos): state for pos, state in self._containers.items()}
        entities = sorted(e._replace(position=move(e.position)) for e in self._primed_tnt)
        return cells, extras, containers, entities

    @_counted
    def canonicalize(self) -> Flyer:
        cells, extras, containers, entities = self._normalized()
        flyer = Flyer(self.phase_x, self.phase_z, self.rng_state, self.push_limit)
        flyer._cells, flyer._piston_blocks = cells, extras
        flyer._containers, flyer._primed_tnt = containers, entities
        return flyer

    @_counted
    def validate(self) -> list[str]:
        problems = []
        for owner, members in self._piston_blocks.items():
            if owner not in self._cells or self._cells[owner].kind != Kind.PISTON:
                problems.append(f"{owner}: piston list has no piston owner")
            if len(members) > self.push_limit:
                problems.append(f"{owner}: piston list exceeds push limit")
            if len(set(members)) != len(members):
                problems.append(f"{owner}: piston list has duplicates")
        for pos, (count, cooldown, powered) in self._containers.items():
            block = self._cells.get(pos)
            if block is None or block.kind not in CONTAINER_CAPACITY:
                problems.append(f"{pos}: inventory has no container")
            elif not 0 <= count <= CONTAINER_CAPACITY[block.kind]:
                problems.append(f"{pos}: TNT count exceeds container capacity")
            if (not 0 <= cooldown <= 8
                    or (cooldown > 0 and block is not None and block.kind != Kind.HOPPER)
                    or type(powered) is not bool
                    or (powered and block is not None and block.kind != Kind.DISPENSER)):
                problems.append(f"{pos}: invalid container state")
        if any(not 1 <= e.fuse <= TNT_FUSE_TICKS for e in self._primed_tnt):
            problems.append("primed TNT fuse must be 1..40 ticks")
        if not all(map(_valid_motion, self._primed_tnt)):
            problems.append("invalid primed TNT offset or velocity")
        return problems

    @_counted
    def iter_sections(self) -> list[tuple[Coord, list[tuple[Coord, Block]]]]:
        sections: dict[Coord, list[tuple[Coord, Block]]] = {}
        for pos, block in self._cells.items():
            key = (pos[0] // 16, pos[1] // 16, pos[2] // 16)
            sections.setdefault(key, []).append((pos, block))
        return [(key, sorted(sections[key])) for key in sorted(sections)]

    @_counted
    def iter_chunk_columns(self) -> list[tuple[tuple[int, int], list[tuple[Coord, Block]]]]:
        columns: dict[tuple[int, int], list[tuple[Coord, Block]]] = {}
        for pos, block in self._cells.items():
            key = (pos[0] // 16, pos[2] // 16)
            columns.setdefault(key, []).append((pos, block))
        return [(key, sorted(columns[key])) for key in sorted(columns)]

    @_counted
    def to_bytes(self) -> bytes:
        problems = self.validate()
        if problems:
            raise ValueError("; ".join(problems))
        cells, extras, containers, entities = self._normalized()
        sections: dict[tuple[int, int, int], list[tuple[int, int]]] = {}
        for (x, y, z), block in cells.items():
            key = (x // 16, z // 16, y // 16)
            index = ((y & 15) << 8) | ((z & 15) << 4) | (x & 15)
            sections.setdefault(key, []).append((index, block.encode()))
        version = _version(entities, cells.values())
        data = bytearray(MAGIC)
        data.extend(struct.pack("<HBBQ", version, self.phase_x, self.phase_z, self.rng_state))
        data.extend(_varint(self.push_limit))
        data.extend(_varint(len(sections)))
        for key in sorted(sections):
            for number in key:
                data.extend(_varint(number))
            records = sorted(sections[key])
            data.extend(_varint(len(records)))
            for index, cell in records:
                data.extend(struct.pack("<HH", index, cell))
        data.extend(_varint(len(extras)))
        for owner in sorted(extras):
            for number in owner:
                data.extend(_varint(number))
            members = extras[owner]
            data.extend(_varint(len(members)))
            for pos in members:
                for number in pos:
                    data.extend(_varint(number))
        data.extend(_varint(len(containers)))
        for pos in sorted(containers):
            for number in pos:
                data.extend(_varint(number))
            count, cooldown, powered = containers[pos]
            data.extend(_varint(count))
            data.extend((cooldown, int(powered)))
        data.extend(_varint(len(entities)))
        for pos, fuse, y_offset, vy, *drift in entities:
            for number in pos:
                data.extend(_varint(number))
            data.append(fuse)
            if version >= _MOTION_VERSION:
                data.extend(struct.pack("<dd", y_offset, vy))
            if version >= _DRIFT_VERSION:
                data.extend(struct.pack("<dddd", *drift))
        return bytes(data)

    @classmethod
    def from_bytes(cls, raw: bytes) -> Flyer:
        reader = _Reader(raw)
        if reader.take(4) != MAGIC:
            raise FormatError("invalid magic")
        version, phase_x, phase_z, rng_state = struct.unpack("<HBBQ", reader.take(12))
        if version not in (1, VERSION, _MOTION_VERSION, _DRIFT_VERSION, _START_VERSION,
                           _OBSERVER_VERSION):
            raise FormatError(f"unsupported version {version}")
        try:
            flyer = cls(phase_x, phase_z, rng_state, reader.varint())
        except ValueError as exc:
            raise FormatError(str(exc)) from exc
        section_count = reader.varint()
        previous_key = None
        for _ in range(section_count):
            cx, cz, sy = reader.varint(), reader.varint(), reader.varint()
            key = (cx, cz, sy)
            if previous_key is not None and key <= previous_key:
                raise FormatError("subchunks are not strictly sorted")
            previous_key = key
            count = reader.varint()
            if not 1 <= count <= 4096:
                raise FormatError("invalid occupied count")
            previous_index = -1
            for _ in range(count):
                index, cell = struct.unpack("<HH", reader.take(4))
                if index >= 4096 or index <= previous_index:
                    raise FormatError("invalid or unsorted local index")
                previous_index = index
                pos = (cx * 16 + (index & 15), sy * 16 + (index >> 8),
                       cz * 16 + ((index >> 4) & 15))
                block = Block.decode(cell)
                if version == 1 and block.kind > Kind.PISTON_ARM:
                    raise FormatError("version 1 contains an unknown block kind")
                if version < _START_VERSION and block.starting:
                    raise FormatError("pending piston starts need version 5")
                if version < _OBSERVER_VERSION and (block.held or block.pending or block.queued):
                    raise FormatError("observer timing bits need version 6")
                flyer._cells[pos] = block
        list_count = reader.varint()
        previous_owner = None
        for _ in range(list_count):
            owner = (reader.varint(), reader.varint(), reader.varint())
            if previous_owner is not None and owner <= previous_owner:
                raise FormatError("piston lists are not strictly sorted")
            previous_owner = owner
            count = reader.varint()
            if not 1 <= count <= flyer.push_limit:
                raise FormatError("invalid piston list length")
            members = []
            previous_member = None
            for _ in range(count):
                member = (reader.varint(), reader.varint(), reader.varint())
                if previous_member is not None and member <= previous_member:
                    raise FormatError("piston members are not strictly sorted")
                previous_member = member
                members.append(member)
            if flyer._cells.get(owner, None) is None or flyer._cells[owner].kind != Kind.PISTON:
                raise FormatError("piston list owner has no piston")
            flyer._piston_blocks[owner] = tuple(members)
        if version >= 2:
            container_count = reader.varint()
            previous_pos = None
            for _ in range(container_count):
                pos = (reader.varint(), reader.varint(), reader.varint())
                if previous_pos is not None and pos <= previous_pos:
                    raise FormatError("container states are not strictly sorted")
                previous_pos = pos
                block = flyer._cells.get(pos)
                count, cooldown, powered = reader.varint(), reader.byte(), reader.byte()
                if block is None or block.kind not in CONTAINER_CAPACITY:
                    raise FormatError("container state has no container block")
                if (count > CONTAINER_CAPACITY[block.kind] or cooldown > 8
                        or (cooldown > 0 and block.kind != Kind.HOPPER) or powered > 1
                        or (powered and block.kind != Kind.DISPENSER)):
                    raise FormatError("invalid container state")
                if (count, cooldown, bool(powered)) == (0, 0, False):
                    raise FormatError("empty default container state must be omitted")
                flyer._containers[pos] = (count, cooldown, bool(powered))
            entity_count = reader.varint()
            previous_entity = None
            for _ in range(entity_count):
                pos = (reader.varint(), reader.varint(), reader.varint())
                fuse = reader.byte()
                y_offset = vy = 0.0
                drift = (0.5, 0.5, 0.0, 0.0)
                if version >= _MOTION_VERSION:
                    y_offset, vy = struct.unpack("<dd", reader.take(16))
                if version >= _DRIFT_VERSION:
                    drift = struct.unpack("<dddd", reader.take(32))
                entity = PrimedTnt(pos, fuse, y_offset, vy, *drift)
                if previous_entity is not None and entity < previous_entity:
                    raise FormatError("primed TNT entities are not sorted")
                previous_entity = entity
                if not 1 <= fuse <= _LEGACY_TNT_FUSE_TICKS:
                    raise FormatError("invalid primed TNT fuse")
                if not _valid_motion(entity) or (version == _MOTION_VERSION and vy > 0):
                    raise FormatError("invalid primed TNT offset or velocity")
                flyer._primed_tnt.append(PrimedTnt(
                    pos, min(fuse, TNT_FUSE_TICKS), *(v + 0.0 for v in entity[2:])))
        if reader.remaining():
            raise FormatError("trailing bytes")
        flyer._successful_calls["load"] += 1
        return flyer

    @_counted
    def save(self, path: str | Path) -> None:
        Path(path).write_bytes(self.to_bytes())

    @classmethod
    def load(cls, path: str | Path) -> Flyer:
        return cls.from_bytes(Path(path).read_bytes())

    @_counted
    def content_hash(self) -> str:
        return sha256(self.to_bytes()).hexdigest()

    @_counted
    def to_json(self, indent: int | None = 2) -> str:
        """Human-readable view of the current editor coordinates and state."""
        data = {
            "format_version": _version(self._primed_tnt, self._cells.values()),
            "phase_x": self.phase_x,
            "phase_z": self.phase_z,
            "rng_state": self.rng_state,
            "push_limit": self.push_limit,
            "blocks": [
                {"position": pos, "kind": block.kind.name.lower(),
                 "moving": block.moving, "direction": block.direction,
                 "powered": block.powered, "sticky": block.sticky,
                 "angry": block.angry, "state": block.state, "starting": block.starting,
                 "held": block.held, "pending": block.pending,
                 "queued": block.queued}
                for pos, block in sorted(self._cells.items())
            ],
            "piston_lists": [
                {"piston": owner, "blocks": members}
                for owner, members in sorted(self._piston_blocks.items())
            ],
            "containers": [
                {"position": pos, "tnt_count": state[0],
                 "cooldown": state[1], "powered": state[2]}
                for pos, state in sorted(self._containers.items())
            ],
            "primed_tnt": [e._asdict() for e in sorted(self._primed_tnt)],
        }
        return json.dumps(data, indent=indent)

    def operation_counts(self) -> dict[str, dict[str, int]]:
        return {"successful": dict(self._successful_calls),
                "failed": dict(self._failed_calls)}


def _varint(value: int) -> bytes:
    if not 0 <= value <= U64_MAX:
        raise ValueError("unsigned variable integer is outside u64 range")
    data = bytearray()
    while value >= 128:
        data.append((value & 127) | 128)
        value >>= 7
    data.append(value)
    return bytes(data)


class _Reader:
    def __init__(self, raw: bytes):
        self.raw = raw
        self.offset = 0

    def take(self, length: int) -> bytes:
        end = self.offset + length
        if end > len(self.raw):
            raise FormatError("truncated file")
        chunk = self.raw[self.offset:end]
        self.offset = end
        return chunk

    def byte(self) -> int:
        return self.take(1)[0]

    def varint(self) -> int:
        value = 0
        for index in range(10):
            byte = self.take(1)[0]
            if index == 9 and byte > 1:
                raise FormatError("variable integer exceeds u64")
            value |= (byte & 127) << (7 * index)
            if not byte & 128:
                if index and byte == 0:
                    raise FormatError("overlong variable integer")
                return value
        raise FormatError("overlong variable integer")

    def remaining(self) -> int:
        return len(self.raw) - self.offset


__all__ = [
    "Block", "CONTAINER_CAPACITY", "Coord", "DIRECTIONS", "Flyer",
    "FormatError", "Kind", "PrimedTnt", "TNT_FUSE_TICKS",
]
