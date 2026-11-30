# MandyMenu

**Join the MandyMenu Discord: <https://discord.gg/xYp9Cfbzqv>**

An in-game mod menu for GTA VI (Xbox Series build 1.0.2.1), running on the
VIctory compatibility layer. Developed by Tsuremen.

**No game files, keys, dumps or assets are included.** You need your own copy
of the game. Not affiliated with or endorsed by the game's developer or
publisher.

## Quick start (batch files)

1. Install [Rust](https://rustup.rs) (default options) and
   [Build Tools for Visual Studio](https://visualstudio.microsoft.com/downloads/)
   with **Desktop development with C++**.
2. Download MandyMenu (**Code > Download ZIP**, then extract it) somewhere
   outside your game folder.
3. Double-click **`Setup-MandyMenu.cmd`**. It checks the tools, asks you to
   pick your game's `game_scarlett_master.exe`, builds the menu (10-30 minutes
   the first time) and adds Microsoft's Direct3D 12 Agility SDK beside it
   (`target\release\D3D12`; without it the game crashes at start on Windows 10).
4. Double-click **`Start-MandyMenu.cmd`** to play, and press **F5** in game.

**Options:** double-click **`Options-MandyMenu.cmd`** to choose how the game
starts. Type an option's number to change it and press Enter to save:

| Option | Choices |
|---|---|
| Console profile | `series-x` (default) or `series-s`: lower resolution and smaller textures, lighter on PCs that struggle |
| DLSS | `auto`, `off`, `quality`, `balanced`, `performance`, `ultraperformance`: NVIDIA cards with the Streamline runtime ([docs/dlss.md](docs/dlss.md)) |
| Ray tracing | `off` or `on`: lit interiors, about a third slower |
| Safe mode | `off` or `on`: plainer emulator settings, slower; try it when the game crashes |

They are kept in `Documents\MandyMenu\launch.txt`, which you can also edit.

Run `Setup-MandyMenu.cmd` again after downloading a newer MandyMenu, or to pick
another copy of the game. Your lists and the menu's `settings.txt` go in
`Documents\MandyMenu`. If the game runs badly, try the Series S profile; if it
crashes, safe mode. Still stuck? Ask in the Discord above.

## Use it with your own VIctory build *(experimental)*

Already playing on another VIctory fork? MandyMenu also comes as one file,
**`xinput1_4.dll`**, that works with any VIctory build:

1. Get `xinput1_4.dll`: build it with
   `cargo build --locked --release -p mandymenu` (it lands in
   `target\release\xinput1_4.dll`).
2. Put it in the folder of **your** `victory.exe`, next to it.
3. Start the game the way you always do, and press **F5** in game.

Windows loads it in place of its own `xinput1_4.dll`, and it passes every
controller call on to the real one, so your pad works as before. It finds the
game, runs the menu on the game's input reads, and draws the box in a window
of its own over the game. That needs the game windowed or borderless, not
exclusive fullscreen. Your lists, `settings.txt` and a `mandymenu.log` go in
`Documents\MandyMenu`, or in `VICTORY_SPAWN_DATA` if you set it.

To turn it off, take the DLL out (or set `VICTORY_SPAWN=0`). With this repo's own
build you don't need it: MandyMenu is already built in, and the DLL stays off
there.

## What it has

- **Player**: heal and repair, god mode on / off, wanted level up / down / clear,
  become the nearest ped (story and mission characters are skipped).
- **Characters**:
  - switch to Jason or Lucia;
  - **Mandy**: become Mandy, or spawn a Mandy next to you;
  - **clones**: clone the nearest ped or yourself, then become the last clone;
  - **Mandy outfits** *(experimental)*: pick one of her looks for the Mandys
    made after it, or put it on the Mandy you are or the nearest one;
  - **Mandy mode** *(experimental)*: nearby peds are swapped for Mandys, up to
    30 at a time. Known issues: some Mandys appear in the air, and peds in
    vehicles are not swapped.
- **Vehicles**: spawn from your list.
- **Items**: give from the game's own item table.
- **Teleport** and **Places**: forward, up, saved spot, named places by category.
- **World**: next weather, hour forward / back, noon, midnight.
- **Settings** *(experimental)*, ported from ZiZc3's
  [VI-Patch](https://github.com/ZiZc3/VI-Patch) for the PS5 build:
  - **First / third person**: switches the on-foot view;
  - **Weather fix**: the season follows the story chapter, so rain, storms and
    fog come back (it steps aside while a mission controls the weather). Kept
    on between starts in `settings.txt` in your data folder.
- **Credits**.

## Keys

| Key | Does |
|---|---|
| F5 | Open / close |
| Page Up / Page Down | Move |
| Home / End | First / last item |
| Delete | Select |
| Insert | Back |

## Build

```powershell
cargo build --locked --release -p victory --features menu
```

`Setup-MandyMenu.cmd` runs this for you. By hand, also put the
[Agility SDK 1.620.2](https://www.nuget.org/packages/Microsoft.Direct3D.D3D12/1.620.2)
DLLs (`build\native\bin\x64`) in `target\release\D3D12`.
The `menu` feature draws the menu box without the emulator's diagnostics.
The menu is `crates/victory-hle/src/modules/spawn.rs`; its box is
`crates/victory-gpu/src/host/panel.rs`. The standalone DLL
(`cargo build --locked --release -p mandymenu`) is `crates/mandymenu`: it
compiles the same menu and adds its own tick hook, box window and XInput
pass-through.

## Run

`Start-MandyMenu.cmd` does this for you. By hand, set `VICTORY_SPAWN=1` when
starting the game, for example:

```powershell
scripts\play.ps1 -Exe <path to game_scarlett_master.exe> -Build release -More @{ VICTORY_SPAWN = '1'; VICTORY_SPAWN_DATA = '<your data folder>' }
```

`VICTORY_SPAWN_DATA` is an optional folder of your own lists:
`vehicles.txt` (a model name a line), `locations.txt`
(`category|name|x|y|z`) and `items.txt` (`hex hash|name`).
`VICTORY_SPAWN_MODELS=name,name,...` replaces the vehicle list.
The menu writes `settings.txt` there for the Settings menu.

The menu checks the game image first and switches itself off on any other build.

## Credits

- **Tsuremen**: MandyMenu.
- **XeMo**: PS5 menu research and the GTA VI native database
  ([basic-menu-src](https://github.com/OnlyMoisties/basic-menu-src),
  [gta6-native-db](https://github.com/OnlyMoisties/gta6-native-db)). The Xbox
  addresses were found in the Xbox image; the code is our own.
- **ZiZc3**: [VI-Patch](https://github.com/ZiZc3/VI-Patch), the PS5 patches the
  Settings menu and Mandy's look are based on; **TaPiOn-** and **idarius**: the
  findings behind its weather fix. Rebuilt for the Xbox image as our own code.
- The emulator underneath: [VIctory](https://github.com/Marvisak/VIctory) and
  the forks listed in [docs/emulator-credits.md](docs/emulator-credits.md).

## License

GPL-3.0-or-later, as VIctory. See [LICENSE](LICENSE).
