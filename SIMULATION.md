# Simulation rules implemented

`Flyer::tick()` performs container/TNT updates, one power stage, then one piston
stage. It returns a `TickReport` with counts. It uses the state already present
in the flyer; it does not validate whether a loaded arrangement is reachable
in Minecraft.

## Chests, hoppers, dispensers, and TNT

The editor can place chests, hoppers, and dispensers. Their contents are
configured in the **Container contents** panel while editing. For this first
iteration, inventories contain TNT only; item counts use the vanilla stack
limit of 64, with 27 chest slots, 5 hopper slots, or 9 dispenser slots.
Individual slot layout is not stored. Chests and hoppers are immovable by
pistons. Dispensers can be moved by pistons and slime or honey, and their
inventory moves with them.

A stationary hopper points toward its output, takes input from the block
directly above, and can transfer TNT between any of the three container types.
Output is attempted before input. A successful transfer moves one TNT and
starts an eight-tick cooldown on the hopper performing the transfer. A powered
hopper is locked. The simulator does not pick up dropped item entities. When
several hoppers are ready in one tick, they are processed in coordinate order
for deterministic results.

A dispenser fires on a rising signal from an adjacent redstone block or rod,
or an adjacent powered observer facing the dispenser. It consumes one TNT and
creates a primed-TNT entity in the block in front of it with a 40-step fuse
(4 seconds at 10 steps per second). The dispenser does not fire repeatedly
while the signal remains on.

## Primed TNT movement

Dispensed TNT starts centred at the bottom of its cell (x and z offsets 0.5)
with `vy = 0.2` and a horizontal speed of 0.02 blocks per game tick at a random
angle. Angles come from a SplitMix64 stream seeded by the saved RNG state,
without advancing it, and are assigned to the dispensers firing on a step in
coordinate order. TNT added by an editor starts wherever and however fast it is
given; the default is at rest.

Each step runs two game ticks, and each game tick does `vy -= 0.04`, moves along
Y, X and then Z by the velocity, and multiplies all three velocities by 0.98.
TNT collides as a 0.98-block cube with any non-moving block, treated as a full
cube: it stops against the face it would reach or cross, and that velocity
component becomes zero. Every crossed cell is checked. A block the TNT already
overlaps along that axis neither pushes nor holds it, and neither does a block in
motion. Resting TNT falls again once its support is gone. There is no ground
friction or bounce, and no bottom of the world.

TNT moves in the TNT stage at the start of each step, before its fuse is
checked, so it moves for 80 game ticks in all. It does not move in the step
that dispensed it.

## Explosions

TNT explodes on the 40th step after it was primed, at the start of the step,
and `TickReport::tnt_detonations` is incremented. The blast has power 4 and is
centred on the TNT's x and z position, 0.06125 above its bottom. One ray goes
through each of the 1352 surface points of a 16×16×16 grid, with its own
strength `4 × random(0.7..1.3)`. While its strength is positive, a ray samples
its cell: a block there subtracts `(blast resistance + 0.3) × 0.3` and is
destroyed if strength remains positive. The ray then advances 0.3 blocks and
loses 0.225. All rays of one explosion finish before its blocks are removed.
TNT expiring on the same step explodes one at a time in entity order, so later
blasts see earlier craters.

Ray strengths come from a SplitMix64 stream seeded by the saved RNG state; it
does not advance that state, so piston order is unaffected. The same state
gives the same crater, independent of the flyer's coordinates.

Destroying an extended (state 1 or 2) piston also destroys its arm, and the
reverse. Blocks a destroyed piston was moving stop moving where they are.
Destroyed cells are block updates for observers. Container contents vanish.
There are no drops, liquids or entity damage.

Bedrock blast resistance, from minecraft.wiki:

| Block | Resistance |
| --- | --- |
| [Slime](https://minecraft.wiki/w/Slime_Block), [honey](https://minecraft.wiki/w/Honey_Block) | 0 |
| [Moving block](https://minecraft.wiki/w/Piston/Technical_components) (any block in motion) | 0 |
| [Glass](https://minecraft.wiki/w/Glass) | 0.3 |
| [Glazed terracotta](https://minecraft.wiki/w/Glazed_Terracotta) | 1.4 |
| [Piston, sticky piston](https://minecraft.wiki/w/Bedrock_Edition_1.20.30) | 1.5 |
| [Piston arm](https://minecraft.wiki/w/Piston/Technical_components) | 1.5 |
| [Chest](https://minecraft.wiki/w/Chest) | 2.5 |
| [Observer](https://minecraft.wiki/w/Observer) | 3 |
| [Dispenser](https://minecraft.wiki/w/Dispenser) | 3.5 |
| [Hopper](https://minecraft.wiki/w/Hopper) | 4.8 |
| [Smooth stone](https://minecraft.wiki/w/Smooth_Stone) | 6 |
| [Block of redstone](https://minecraft.wiki/w/Block_of_Redstone) | 6 |
| [Rod (lightning rod)](https://minecraft.wiki/w/Lightning_Rod) | 6 |

## Power stage

Stationary rods and powered observers hard-power a solid block directly in the
direction they face. The solid kinds are slime, honey, smooth stone, and glazed
terracotta. A rod or redstone block soft-powers each adjacent piston, and a
powered observer soft-powers an adjacent piston only when facing it. The piston
ignores every source and hard-powered neighbour directly in front of it.
Moving sources emit no power; moving targets receive none. Piston power is
calculated from the stage's starting arrangement and cached until the next
power stage. The cache is cleared when a piston moves. Finally, all observers
are turned off, including moving observers.

## Observers

One simulator tick is one redstone tick (two game ticks). An observer's stored
direction is its output (back); it watches the block on the opposite side.
A stationary, unpowered observer whose watched cell is updated during a tick is
powered at the end of that tick, so the next power stage consumes a one-tick
pulse after a one-tick delay. Updates are:

- a block moved into or out of the cell, including a piston arm;
- a piston starting to extend or retract;
- an observer turning off (so a watcher pulses one tick after its source);
- a dispenser activating (rising signal, even if empty).

Clearing `moving` flags, finishing a movement, the `angry` flag, container
contents, and placing blocks are not updates.

## Piston start delay

As on Bedrock, a powered retracted piston takes one step before it starts to
extend. At its turn in the piston stage it only records a pending start: it
stays in state 0 and movable. At its next turn it attempts to extend, whether
or not it is still powered. The pending start travels with a moved piston. A
one-step observer pulse therefore gives:

| Step | After the step | Movable |
| --- | --- | --- |
| 1 | delay (state 0, start pending) | yes |
| 2 | extending (state 1) | no |
| 3 | extended (state 2) | no |
| 4 | retracting (state 3) | no |
| 5 | retracted (state 0) | yes |

A piston that stays powered stays extended. Retraction has no delay. A failed
attempt drops the pending start and makes the piston angry; an angry piston
retries without a new delay.

## Bedrock20 timing

`Flyer::tick_bedrock20(gt)` simulates at 20 game ticks (GT) per second, with
`gt` counted from 1. Odd GT are P-ticks and even GT are C-ticks. The viewer uses
this by default (**Display → Bedrock 20 GT** turns it off). `tick()`, fastsim,
the graph and the bank keep the timing above, where one step is 2 GT.

- A C-tick does the work of one `tick()` apart from observers: primed TNT,
  containers, the power stage and the piston stage. Pistons therefore act only
  on C-ticks, with a 2 GT start delay and 2 GT movement. P-ticks change only
  observers.
- A change on even GT N is detected on GT N+1. The observer turns on at GT N+3,
  is lit for GT N+3 and N+4, and turns off at N+5. Pistons read it at N+4.
- An observer turning on is an update. A watching observer turns on 2 GT after
  its source. Turning off is not an update.
- A detection made while an observer is lit or already pending gives another
  pulse (back-to-back pulses leave it lit). Detections due on the same GT are
  one pulse.
- A moved observer still outputs immediately: it lands lit, for 2 GT, and that
  is an update too. It detects updates while moving. A moving observer cannot
  light, so a pulse that falls due then waits for the next P-tick after landing.
- A lit observer ignores detections once the piston behind it is retracting.
- Observers already lit at GT 1, in a state with no pending or held observers,
  count as turning on then.
- TNT fuses, hopper cooldowns and dispensers count the same real time as before
  (for example, a fuse is 80 GT). They advance on C-ticks only, so TNT still
  moves two game ticks at a time.

Saved states keep the timing in three observer bits: `queued` (detected on a
C-tick), `pending` (lights at the next P-tick) and `held` (in its second lit
GT). A legacy tick also accepts such a state: held observers turn off and
pending or queued ones light. Without observer detections, `2n` GT give the same
state as `n` `tick()` calls.

These are modelling assumptions, not measurements against the game.

## Piston stage and chunks

All nonmoving, unpowered pistons have `angry` cleared before any piston update.
Moving pistons keep `angry`. The chunks that contain blocks at this point form
the fixed chunk list for this tick. Chunks use world-aligned boundaries:
`(local_x + phase_x).div_euclid(16)` and the same for Z. The stored disk
subchunks use local boundaries, so the two groupings may differ.

One SplitMix64 draw advances the flyer's saved RNG state and provides the tick
shuffle seed. Chunk order is a Fisher–Yates shuffle of sorted chunk positions.
Each chunk's piston positions are read when that chunk's turn starts, sorted,
then Fisher–Yates shuffled with a seed derived from the tick seed and the
chunk's position relative to the occupied chunk set. This keeps the order
unchanged when saving shifts flyer coordinates. Moving pistons are omitted.
Each candidate is checked again before
its update because an earlier piston may have moved it.

An angry piston that was moving during the clearing pass can finish moving
before its destination chunk's turn, then act without power in that chunk.

## Discovering blocks to move

The piston first discovers the full source set without modifying the world.
For extension, the first block is directly in front and movement follows the
piston's facing. For a sticky retraction, the block immediately in front is
deleted first; discovery starts two blocks ahead and movement goes toward the
piston. A directly pulled glazed terracotta block is ignored.

For each selected block, an occupied destination adds its occupant to the set
as a pushed obstruction. A selected slime or honey block also adds all six
face neighbours that it sticks to. Slime and honey do not stick to each other;
neither sticks to glazed terracotta. Any immovable neighbour is skipped by
adhesion. Immovable destinations fail the move. The initiating piston is
immovable and nonsticky for its own move. Other immovable blocks are moving
blocks, piston arms, hoppers, chests, dispensers, and pistons in states 1, 2, or 3. Each source counts once
toward `push_limit`; the initiating piston and its arm do not count.

The search repeats until no new blocks appear. If it fails, extension remains
in state 0 and becomes angry; a failed sticky pull still retracts without
pulling. On success, all source blocks are removed before any destinations are
filled. The destination blocks have `moving=true`, and their positions are
stored in the piston list. A successful extension creates a nonmoving arm in
front and enters state 1. A retraction removes whatever was in front, then
enters state 3. State 1 or 3 clears `moving` on listed destinations, empties
the list, and enters state 2 or 0 respectively.
An observer in that list becomes `powered=true` as soon as its movement
finishes. The next power stage consumes that pulse and turns it off.

The retraction discovery uses the same obstruction rule as extension: an
attached block can push a further movable obstruction backward. Glazed
terracotta can join through that collision, though it cannot be pulled
directly or by adhesion.
