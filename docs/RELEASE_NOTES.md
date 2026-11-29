**RuffleVita** — play Flash games (`.swf`) on your PS Vita. Built on [Ruffle](https://ruffle.rs). Made by İbrahim Doğan.

### What's new in 1.4.0

**Explore is back.**

- **A new source.** Silvergames closed its Flash archive, so Explore stopped loading. Explore now browses the [Internet Archive](https://archive.org/details/softwarelibrary_flash_games)'s Flash games collection: about 6,500 games, each with the archive's picture of it.
- **Sort by most downloaded, name or newest.** A game's size shows once you rest on it.
- The old catalog on your memory card is replaced the first time Explore opens. Games you already downloaded stay in your library.

**More games work.**

- **Pictures a game draws itself are no longer blank.** Rokko Chan's stages were black and Nitrome Must Die's levels showed only the enemies.
- **Games can connect to a server.** `XMLSocket` and `Socket` open real TCP connections instead of failing right away. So far this has only run on the desktop build, so tell me how it goes on your Vita.
- **FlashVars and the game's address.** Put a `Game.ini` next to `Game.swf` with `url = ...` and `flashvars = ...` for games that read them.
- A `%` in a game's file name no longer keeps it from loading.

**Bubbles and launchers.**

- **Open any game file.** A bubble's `game.txt` and a launcher's `param=` can name any `.swf` on the Vita, including `app0:game.swf` inside the bubble itself. Games opened from `app0:` keep their saves per bubble.
- Add your bubbles again after updating to bring them up to date.

**Less memory, less work.**

- **Games with many classes need less memory.** Papa Louie 3: When Sundaes Attack needs about 58 MB less. It still doesn't fit the Vita.
- `copyPixels` and `perlinNoise` do less work per frame.

### Install

1. Download **`rufflevita.vpk`** below and install it with **VitaShell**. It updates RuffleVita in place.
2. Put your `.swf` files in **`ux0:data/FlashGames/`** (subfolders work), or find some in Explore (**R** in the library).
3. Launch **RuffleVita** from the home screen.

Requires a Vita with HENkaku / Ensō; Explore also needs Wi-Fi. Saves, settings and `log.txt` live in `ux0:data/rufflevita/`. Please attach `log.txt` to bug reports.

Games offered in Explore belong to their authors and are downloaded from the Internet Archive's public collection. RuffleVita is not affiliated with the Internet Archive.
