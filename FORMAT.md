# FastFlyer file format, versions 2 to 6

Files use the `.flyer` extension. All multibyte integers are little endian.
Unsigned variable integers use seven payload bits per byte, with the high bit
indicating another byte. Decoders reject overlong encodings and trailing data.
Readers accept versions 1 to 6. Writers emit version 6 only when some observer
is held, pending or queued (see [bedrock20 timing](SIMULATION.md#bedrock20-timing)),
otherwise version 5 only when some piston
has a pending start, otherwise version 4 only when some primed TNT
moves upward or horizontally or has a horizontal offset other than 0.5,
otherwise version 3 only when some has a nonzero height offset or vertical
velocity, and version 2 otherwise. Versions 5 and 6 have the version 4 layout.
Older readers cannot read files of a newer version.

| Field | Encoding |
| --- | --- |
| Magic | four ASCII bytes `FFLY` |
| Version | `u16`, currently 2 to 6 |
| X phase | `u8`, 0–15 |
| Z phase | `u8`, 0–15 |
| RNG state | `u64` |
| Push limit | unsigned variable integer, default 12 in new flyers |
| Subchunk count | unsigned variable integer |
| Subchunks | as below, sorted by `(chunk_x, chunk_z, section_y)` |
| Piston-list count | unsigned variable integer |
| Piston lists | as below, sorted by piston coordinate `(x, y, z)` |
| Container-state count | unsigned variable integer (version 2) |
| Container states | as below, sorted by coordinate `(x, y, z)` |
| Primed-TNT count | unsigned variable integer (version 2) |
| Primed-TNT entities | as below, sorted by position, fuse, then the version 3 and 4 fields in file order |

Each subchunk has `chunk_x`, `chunk_z`, and `section_y` as unsigned variable
integers, then an unsigned variable integer occupied count. It then contains
that many `(index: u16, cell: u16)` records. The occupied count is 1–4096;
empty subchunks are omitted. Records are sorted by index and may not repeat.
The index packs coordinates inside the subchunk as `(y << 8) | (z << 4) | x`.

Each piston list has its owner's `x, y, z` as unsigned variable integers,
followed by its length and then each member's `x, y, z` in `(x, y, z)` order.
The owner must contain a piston. A member need not have its own block record,
so intermediate states can be represented. No member repeats within one list.
The same member may occur in multiple lists. Empty lists are omitted. A list
may have at most the file's push limit members.

Each container state has its block coordinate, TNT count (unsigned variable
integer), hopper cooldown (`u8`, 0–8), and dispenser powered state (`u8`, 0 or
1). Only non-default states are stored. The coordinate must contain a hopper,
chest, or dispenser; only hoppers may have a nonzero cooldown, and only
dispensers may have `powered=1`. TNT counts are bounded by the container's
item capacity: hopper 320, chest 1728, dispenser 576. Version 1 files have no
container or entity sections.

Each primed-TNT entity has its position and fuse (`u8`, 1–40 remaining
simulator steps; 10 steps are one second). Version 3 adds, for every entity, the
height offset of its bottom above the position's `y` (IEEE 754 `f64`, in
`[0, 1)`) and its vertical velocity (`f64`, blocks per game tick, in
`[-2, 0]`, or `[-2, 2]` in version 4). Both are zero in version 2. Version 4 then
adds, for every entity, the x and z offsets of its centre from the position's `x`
and `z` (`f64`, in `[0, 1)`) and the x and z velocities (`f64`, in `[-2, 2]`).
Offsets are 0.5 and velocities zero in earlier versions. Multiple entities may share a
position. Older version-2 writers used an 80-step fuse: readers accept stored
values 41–80 and load them as 40. Writers never emit values above 40.
Explosions have no seed field of their own; it is derived from the RNG state.

Cell bits:

| Bits | Meaning |
| --- | --- |
| 0–3 | Kind: 0 air, 1 slime, 2 honey, 3 smooth stone, 4 glass, 5 glazed terracotta, 6 redstone block, 7 observer, 8 rod, 9 piston, 10 piston arm, 11 hopper, 12 chest, 13 dispenser |
| 4 | Moving, valid for every non-air kind |
| 5–7 | Direction, for observer, rod, piston, hopper, dispenser |
| 8 | Observer powered / piston sticky |
| 9 | Piston angry / observer held: powered, in its second lit game tick (version 6 only) |
| 10–11 | Piston state, 0–3 / observer bit 10: pending, bit 11: queued (version 6 only) |
| 12 | Piston start pending (version 5 only) |
| 13–15 | Reserved, zero |

Directions are `0=+x, 1=-x, 2=+y, 3=-y, 4=+z, 5=-z`.
Fields unused by a kind must be zero. Every combination of a piston's moving,
direction, sticky, angry, and state fields is representable. No gameplay
validity rules other than kind-specific stored state are applied by the storage
layer.

Coordinates in memory and in the Python editor may be negative. Saving shifts
X and Z by multiples of 16 so the minimum of all stored coordinates and list
references lies in 0–15, preserving the X/Z phases. Y is shifted so the
minimum stored Y is 0. Loading produces those nonnegative canonical
coordinates. This translation changes the coordinate frame; callers that keep
external coordinate references must translate those references too.
The Rust implementation uses signed 64-bit coordinates; both writers reject
canonicalized coordinates outside `0..2^63-1`. There is no fixed flyer size or
30-block bounding box.

The 64-bit RNG field is the complete state of SplitMix64. On each draw, add
`0x9E3779B97F4A7C15` modulo 2^64 to the state, then apply the usual
SplitMix64 output mixing (`0xBF58476D1CE4E5B9`,
`0x94D049BB133111EB`). Both libraries expose `next_random_u64()`.
Operation counters are editor metadata and are never written to `.flyer` files.
