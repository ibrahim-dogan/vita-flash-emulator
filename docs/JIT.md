# AS3 JIT (experimental)

`core/src/avm2/jit.rs` and `jit/` compile AS3 methods to ARM code while a game
runs. It is on by default (*Game settings > Faster code*, read when a game
starts). If the app crashes while a game's code is compiled, `src/compiler.rs`
finds the crash dump at the next start and leaves the compiler off for that game.
`RUFFLEVITA_JIT=0/1` overrides the setting. It only exists on 32-bit ARM; desktop
builds interpret.

- A method compiles on its second call. Compiled code works on the
  interpreter's own stack frame, so it can hand a method back at any op.
- Each op is inline or goes through a helper that runs the interpreter's code.
  A wrong type guess takes the slow path, or continues in the interpreter.
- Methods in the AOT table (`docs/AOT.md`) are compiled too: the JIT knows more
  about the values it meets. The AOT code is used where the JIT gives up.
- Natives that neither fail nor ask for their caller (`function::is_plain`: `x`,
  `alpha`, `length` and the like) are called without an activation, compiled or not.
- Tiny methods run without an interpreter activation (`jit/leaf.rs`). A call
  site that always meets the same receiver class gets a tiny method compiled
  into it (`jit/inline.rs`), behind a check of the receiver's vtable.
- Methods of up to 64 ops are taken in whole (`jit/body.rs`): their ops follow
  the caller's, their locals are at the end of its frame. After a wrong guess
  the interpreter finishes the body, then the caller.
- Code goes into one VM-domain block of 8 MB, or 4 MB (all the Vita gave so
  far). Code that was replaced makes room. When it's three quarters full,
  inlining stops. When it's full, methods that didn't run for 60 frames give
  their room away, the oldest first, and are compiled anew if they're called
  again; if the room is in pieces, the cheapest stretch is cleared (`make_room`).
  Earn to Die 2, driving: 12.1 to 9.3 million instructions a frame under qemu.

Variables: `RUFFLEVITA_JIT=0/1` (overrides the setting), `_JIT_THRESHOLD`,
`_JIT_LOG=1`, `_JIT_ROOM=n` (KB, to test with little room), `_JIT_MAX` and `_JIT_MASK` (to bisect), `_JIT_DUMP`, `_JIT_AOT=1`
(keep AOT code), `_JIT_LEAVES=0`, `_JIT_BODIES=0`, `_JIT_WATCH=n` (calls per site to watch before
inlining; use 1 for tests, which are too short to get there otherwise).

## On a Vita (2026-12-28)

Milliseconds of game logic per frame, two runs each, within 0.4 ms of each other
where repeated:

| Game | JIT off | JIT on |
|---|---|---|
| Happy Wheels, in a level (frames 1000-1200) | 88.8 | 45.1 |
| 3D Taxi Racing, race (frames 1550-1650) | 226 | 101.6 |

About 8 ms (Happy Wheels) and 18 ms (Taxi) of that came with the small-object
pool (`core/src/rv_alloc.rs`), which every game uses.

## Checked under qemu (2026-12-28)

- Ruffle's suite as ARMv7: same results with the JIT off and on (compile on the
  first call). All pass.
  With the JIT on, also with qemu's Cortex-A9 model.
- 3D Taxi, 2400 frames: every draw command and all 93,930 shapes it draws are
  equal with the JIT off and on. Bloons TD 3, 500 frames: equal draw commands.
- Happy Wheels, 950 frames: one of two results, with the JIT off as well as on.
  Its menu depends on memory addresses; changing malloc's settings flips it.
- With inlining from the first call on: both suites pass, and five games (3D Taxi,
  Happy Wheels, Kingdom, Bloons TD 3, Road of the Dead; 500-1700 frames) draw
  equal frames.
- Soak, before the inlining and the pool: 19 local games, 3000-5000 frames each with scripted input, Cortex-A9
  model. No crash; 18 equal with the JIT off and on (some are AS2, which the JIT
  doesn't touch), Happy Wheels except for the 91 menu frames above.
- Second soak, other input, 2500-2800 frames: no crash, 17 equal. 1-on-1 Soccer
  differed in a few frames, but it does that rarely with the JIT off too (1 of 20
  runs under load; 0 of 20 with it on).

Guest instructions per frame with the first version, opt-level 3 with the AOT code:

| Game | JIT off | JIT on |
|---|---|---|
| 3D Taxi Racing, race | 183.0 M | 57.1 M |
| Happy Wheels, in a level | 28.0 M | 27.8 M (AOT covers its physics) |
| Kingdom, title | 5.2 M | 4.6 M |
| Bloons TD 3 | 4.5 M | 4.5 M |

## Measured on a Vita (2026-12-30, 1.5.0)

- Earn to Die 2, first level before the car drives: 386 ms a frame while code
  kept its room for good, 130 ms since unused code gives it away. Driving still
  takes over a second: the methods that run in every frame need nearly all of
  the 4 MB by themselves, about 60 bytes for each op, so shorter code or a
  larger area is what would help, not other rules for `make_room`.
- Plazma Burst 2: 22 to 26 of 30 frames per second in the first level.
