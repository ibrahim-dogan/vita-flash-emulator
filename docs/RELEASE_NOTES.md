**RuffleVita** — play Flash games (`.swf`) on your PS Vita. Built on [Ruffle](https://ruffle.rs). Made by İbrahim Doğan.

### What's new in 1.5.0

**Faster.**

- **ActionScript 3 games are compiled to the Vita's own code while they run.** Happy Wheels spends about half as long on each frame, from 89 to 46 ms, and so does 3D Taxi Racing, from 226 to 103 ms. If a game crashes with compiled code, RuffleVita notices at the next start and runs that game without it. The setting is *Faster code* in a game's settings.
- **ActionScript 1 and 2 games run faster too.** Super Smash Flash 2 (demo 0.5a) now plays at 22 to 30 of its 30 frames per second.
- Boxhead 2Play starts and plays now. It is still slow, 18 to 22 of its 50 frames per second.
- **Long sessions run out of memory less often.** Memory that a game no longer uses is given back bit by bit while you play.

**Buttons that fit the game.**

- **RuffleVita finds the keys a game uses** and sets the buttons of a new game to them. The keys are listed when the game starts and on the pause menu, and you can change each button in the game's controls.
- Text fields take Backspace, Enter and the arrow keys.

**A new look.**

- Library, Explore and messages are redrawn and calmer: what a button does is only written at the bottom of the screen.
- A game's controls are shown around a picture of the Vita.
- Explore has shelves to browse.
- The speed display shows how fast a game runs compared to the speed it was made for, as a number, with a graph, or with all details.

**Games that look right.**

- Glow, shadow, blur, bevel and colour filters are drawn, and so are blend modes such as Overlay and Difference.
- Cartoon Network games no longer leave their previous screen on top (Samurai Jack, Scooby-Doo).
- Shopping Cart Hero 3 saves.
- Learn to Fly 2 no longer stops at an empty screen when it starts.
- Swords and Sandals 2 no longer stays black when it starts.

**Known limits.**

- Papa Louie 3 and Super Mario Bros. Crossover need more memory than the Vita has.
- Games that need Stage3D, such as Dream Car Racing EVO, don't run. RuffleVita now says so.

### Install

1. Download **`rufflevita.vpk`** below and install it with **VitaShell**. It updates RuffleVita in place.
2. Put your `.swf` files in **`ux0:data/FlashGames/`** (subfolders work), or find some in Explore (**R** in the library).
3. Launch **RuffleVita** from the home screen.

Requires a Vita with HENkaku / Ensō; Explore also needs Wi-Fi. Saves, settings and `log.txt` live in `ux0:data/rufflevita/`. Please attach `log.txt` to bug reports.

Games offered in Explore belong to their authors and are downloaded from the Internet Archive's public collection. RuffleVita is not affiliated with the Internet Archive.
