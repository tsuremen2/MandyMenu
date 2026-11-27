# MandyMenu

An in-game mod menu for GTA VI (Xbox Series build 1.0.2.1) running on this
VIctory fork. Developed by Tsuremen.

**No game files, keys, dumps or assets are included.** You need your own copy
of the game. Not affiliated with or endorsed by the game's developer or
publisher.

## Build

```powershell
cargo build --locked --release -p victory --features menu
```

The `menu` feature draws the menu box without the emulator's diagnostics.
The code is in `crates/victory-hle/src/modules/spawn.rs` (menu) and
`crates/victory-gpu/src/host/panel.rs` (the box).

## Run

Set `VICTORY_SPAWN=1` when starting the game, for example:

```powershell
scripts\play.ps1 -Exe <path to game_scarlett_master.exe> -Build release -More @{ VICTORY_SPAWN = '1'; VICTORY_SPAWN_DATA = '<your data folder>' }
```

`VICTORY_SPAWN_DATA` is an optional folder of your own lists:
`vehicles.txt` (a model name a line), `locations.txt`
(`category|name|x|y|z`) and `items.txt` (`hex hash|name`).
`VICTORY_SPAWN_MODELS=name,name,...` replaces the vehicle list.

The menu checks the game image first and switches itself off on any other build.

## Keys

| Key | Does |
|---|---|
| F5 | Open / close |
| Page Up / Page Down | Move |
| Home / End | First / last item |
| Delete | Select |
| Insert | Back |

## What it has

- **Player**: heal and repair, god mode on / off, wanted level up / down / clear,
  become the nearest ped (story and mission characters are skipped).
- **Characters**: switch to Jason or Lucia.
- **Vehicles**: spawn from the list.
- **Items**: give from the game's own item table.
- **Teleport** and **Places**: forward, up, saved spot, named places by category.
- **World**: next weather, hour forward / back, noon, midnight.
- **Credits**.

## Credits

- Tsuremen: MandyMenu.
- XeMo: PS5 menu research and the GTA VI native database
  (<https://github.com/OnlyMoisties/basic-menu-src>,
  <https://github.com/OnlyMoisties/gta6-native-db>). The Xbox addresses were
  found in the Xbox image; the code is our own.
- [VIctory](https://github.com/Marvisak/VIctory) and the forks this one builds
  on (see README.md). GPL-3.0, see LICENSE.
