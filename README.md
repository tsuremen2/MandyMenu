# MandyMenu

An in-game mod menu for GTA VI (Xbox Series build 1.0.2.1), running on the
VIctory compatibility layer. Developed by Tsuremen.

**No game files, keys, dumps or assets are included.** You need your own copy
of the game. Not affiliated with or endorsed by the game's developer or
publisher.

## What it has

- **Player**: heal and repair, god mode on / off, wanted level up / down / clear,
  become the nearest ped (story and mission characters are skipped).
- **Characters**: switch to Jason or Lucia.
- **Vehicles**: spawn from your list.
- **Items**: give from the game's own item table.
- **Teleport** and **Places**: forward, up, saved spot, named places by category.
- **World**: next weather, hour forward / back, noon, midnight.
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

The menu checks the game image first and switches itself off on any other build.

## Credits

- **Tsuremen**: MandyMenu.
- **XeMo**: PS5 menu research and the GTA VI native database
  ([basic-menu-src](https://github.com/OnlyMoisties/basic-menu-src),
  [gta6-native-db](https://github.com/OnlyMoisties/gta6-native-db)). The Xbox
  addresses were found in the Xbox image; the code is our own.
- The emulator underneath: [VIctory](https://github.com/Marvisak/VIctory) and
  the forks listed in [docs/emulator-credits.md](docs/emulator-credits.md).

## License

GPL-3.0-or-later, as VIctory. See [LICENSE](LICENSE).
