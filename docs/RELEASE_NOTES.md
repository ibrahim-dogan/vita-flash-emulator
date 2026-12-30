**RuffleVita** — play Flash games (`.swf`) on your PS Vita. Built on [Ruffle](https://ruffle.rs). Made by İbrahim Doğan.

### What's new in 1.5.0

This release makes Flash games in general faster, lighter on memory and closer to how they should look. The games named below are only examples.

**Faster**

- **ActionScript 3 games are now compiled to the Vita's own code while they run.** How much a game gains depends on its scripts; Happy Wheels, for example, needs about half the time for each frame. If a game crashes with compiled code, RuffleVita runs it without from then on. You can also switch *Faster code* off in a game's settings.
- **ActionScript 1 and 2 games run faster too**, and so does drawing. Super Smash Flash 2, for example, now plays close to its full speed.
- **Games use less memory**, and what they no longer need is given back while you play, so large games and long sessions run out of it less often.

**Buttons that fit the game**

- RuffleVita finds the keys a game uses and sets the buttons of a new game to them. You see them when the game starts and on the pause menu, and can change each one.
- Text fields take Backspace, Enter and the arrow keys.

**A new look**

- The library, Explore, the controls and all messages are redrawn, calmer and easier to read.
- The speed display can be a number, a graph or all details.

**Games that look and work right**

- Glow, shadow, blur, bevel and colour filters are drawn now, and so are many more blend modes.
- Many smaller fixes for pictures, loading and saving: a previous screen that stayed on top, games that stopped at an empty screen, saves that got lost.

**Known limits**

- Games with a lot of physics, 3D or objects on screen can still be slow, and a few very large ones need more memory than the Vita has.
- Games that need Stage3D don't run. RuffleVita now says so.

### Install

1. Download **`rufflevita.vpk`** below and install it with **VitaShell**. It updates RuffleVita in place.
2. Put your `.swf` files in **`ux0:data/FlashGames/`** (subfolders work), or find some in Explore (**R** in the library).
3. Launch **RuffleVita** from the home screen.

Requires a Vita with HENkaku / Ensō; Explore also needs Wi-Fi. Saves, settings and `log.txt` live in `ux0:data/rufflevita/`. Please attach `log.txt` to bug reports.

Games offered in Explore belong to their authors and are downloaded from the Internet Archive's public collection. RuffleVita is not affiliated with the Internet Archive.
