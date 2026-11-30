# MandyMenu

**Join the MandyMenu Discord: <https://discord.gg/xYp9Cfbzqv>**

An in-game mod menu for GTA VI (Xbox Series build 1.0.2.1), running on the
VIctory compatibility layer. Developed by Tsuremen.

**No game files, keys, dumps or assets are included.** You need your own copy
of the game. Not affiliated with or endorsed by the game's developer or
publisher.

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

The `menu` feature draws the menu box without the emulator's diagnostics.
The menu is `crates/victory-hle/src/modules/spawn.rs`; its box is
`crates/victory-gpu/src/host/panel.rs`.

## Run

Set `VICTORY_SPAWN=1` when starting the game, for example:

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
