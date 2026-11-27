# Starts the title with the settings this fork is played with (README.md, "How to run it").
#   scripts\play.ps1 -Exe <path of your own copy's executable>
# -Safe         without the newer, faster ways (the first thing to try when something is wrong)
# -RayTracing   the title's own ray-traced indirect light: lit interiors, about a third slower
# -Console      series-x (the default since 2026-11-27: the only profile played) or series-s
# -Dlss         quality (the default since 2026-11-27: sharp, no artifacts; user, run x-dlss-a), off, balanced, performance, ultraperformance or dlaa: NVIDIA DLSS Super Resolution in place of the
#               title's upscaler (docs\dlss.md); needs the Streamline 2.14.16 runtime in -StreamlineDir
# -Build        target\diag (the default, the build all measurements are of) or target\release
# -More         other settings: -More @{VICTORY_PANEL='1'}
# Run it from a normal window, not as administrator: the driver then keeps its shader cache elsewhere.
param(
    [Parameter(Mandatory)][string]$Exe,
    [switch]$Safe,
    [switch]$RayTracing,
    [ValidateSet('diag', 'release')][string]$Build = 'diag',
    [ValidateSet('series-x', 'series-s')][string]$Console = 'series-x',
    [ValidateSet('off', 'quality', 'balanced', 'performance', 'ultraperformance', 'dlaa')][string]$Dlss = 'quality',
    [string]$StreamlineDir = 'C:\streamline-2.14.16',
    [hashtable]$More = @{}
)
# Base: cool_fox's launcher settings (codec-d Play-VIctory.cmd pareto-residency). With exactly these, this build ran
# 13-13.5 fps at ~11,600 draws in Series S, against 10-12 with this script's earlier extras (run parity1, 2026-11-26).
$settings = @{
    VICTORY_TEXTURE_NO_WAIT = '1'; VICTORY_RELAY = '2'; VICTORY_WIDE_BACK = '1'; VICTORY_CARD_REHASH_RUNS = '1'
    VICTORY_JOIN_COPIES = '1'; VICTORY_INDIRECT_WINDOW = '1'; VICTORY_RELAY_COPY = '1'; VICTORY_CARD_STEPS = '2'
    VICTORY_INDIRECT_BATCH = '2'; VICTORY_MAP_THREADS = '1'; VICTORY_CARD_AWAKE = '1'; VICTORY_SHOW_AFTER = '1'
    VICTORY_AMBIENT = '0.8'; VICTORY_AMBIENT_AIR = '1.5'; VICTORY_LEVELS_ON_DEMAND = '1'
    # Title buffers of 64 KiB and more get a copy in the card's memory (default 4 MiB here): 12 -> 14-16 fps in
    # Series S at ~5,500 draws, copy-back 34 -> 15 ms (runs play-s vs s64, 2026-11-26).
    VICTORY_CARD_BUFFERS_MIN_KB = '64'
    # --- this fork's picture fixes on top ---
    # No paired waves (as cool_fox): with them the lower-screen smear and the blocks on the water stayed (the water
    # volumetrics 5dc3b259/6f225b64 come out wrong paired); off, both gone and the card's time halved (33 ms), 8 wave64
    # programs left out (runs s64 vs s64np, 2026-11-26). '1' brings them back (paired where needed).
    VICTORY_WAVE_PAIRS = '0'
    # Cascade shadows: the wave64 form "without skips, scalars followed" made exact for the tiled cascade renderers
    # (avatarmanz #82 / sawetco via Proudnoob4). Replaces VIcky's 14-program VICTORY_WAVE_DEEP_SKIPS_NOT exclusion, which
    # PORT_CBV defeated (blocks back, runs s-new-b / s-cbv0); with this and no exclusion the deck shadows are clean with
    # PORT_CBV on (user, Series X run x-exact-e, 2026-11-27). CASCADE_EXACT alone, exclusion kept, stayed blocky (x-exact-b).
    # Exact for the 14 tiled cascade renderers alone: '1' (every program) turned the sun black and brought the smear back
    # through other programs' deep forms (x-exact-e, x-sun-all14).
    VICTORY_CASCADE_EXACT = '191ecaed66eea3b1,be6ce5d849d51127,ab5455fc6abb804f,922e1d0ee1e19a85,d7db57731ada919b,65de113e23fa4fdd,804b342cb4b9d1e9,31d703207b51549a,466ec41d3f9d24c0,56f3bf2d9388e5a7,240cb516c1af0bc3,1d44a723bdebbf27,b4b0427232707598,abd7a22106898c66'
    VICTORY_AMBIENT_REFLECT = '0.5'
    # shaders to leave out, edited while the game runs (skip.txt next to the scripts folder)
    VICTORY_SKIP_FILE = (Join-Path $PSScriptRoot '..\skip.txt')
    VICTORY_SKIP_PIPELINES = 'none'
}
if ($Safe) {
    $settings.VICTORY_UNDER_WIDE = '0'; $settings.VICTORY_LAND_ECHO = '0'
} else {
    $settings.VICTORY_THIN = '1'; $settings.VICTORY_JOIN_PARTS = '8'; $settings.VICTORY_UPLOAD_AHEAD = '1'
    # This fork's own speed switches are off until each measures faster in-run on top of this base (2026-11-26):
    # prepare-ahead, card-steps self, committed-texture cache, pipe-wait overlap, draw fast, stretch, DirectStorage
    # fast, views-remade quiet, DRED breadcrumbs, title priorities, VInAMD's window budget. Off before that, measured:
    # UPLOAD_PIPE, HEAP_TEX_LEAN, HEAP_SYNC_CUT, RELEASE_LATER, STAGES_PIN (+2.6 ms a frame together, bench flip4);
    # POOL_FIT (184 ms of waits, run latest1); STAGES_SPLIT (72 ms, run allon1); WIDE_OWN; HEAP_SYNC_AHEAD.
    # In-run on this base (bench flip5, Series S, ~7,300 draws, 15 fps), on minus off: prepare-ahead +1.2 ms [-0.5, 3.5]
    # (0 snapshots left to take with CARD_BUFFERS_MIN_KB=64), card-steps self +1.1 [0.3, 2.0], pipe-wait overlap +1.1
    # [-0.2, 2.7], draw fast +0.35 [-0.8, 1.5], committed-texture cache -0.7 [-1.7, 0.3]: none kept.
    $settings.VICTORY_PREPARE_AHEAD_DEPTH = '10'
    # The submission's tail (card-copy list recording, queue calls) on an ordered thread of its own: in-run flip
    # -3.16 ms a frame [95% -5.27, -1.12], -4.4% (bench flip10, Series S, ~7.5k draws, 2026-11-27).
    $settings.VICTORY_EMIT_WORKER = '1'
    # Guard look-ups share the guards' lock (the refresh's helpers queued on it exclusively, profile prof3): in-run
    # flip with the emitter on -2.05 ms [95% -3.85, -0.36] (bench flip14; before the emitter -0.73 [-3.65, 1.94], flip6).
    $settings.VICTORY_GUARDS_RWLOCK = '1'
    # Card copies with uploads pending are queued instead of every copy being looked at each submission (~6k queued
    # vs ~2M looked at a second): in-run flips -1.32, -1.47, -1.15 ms, pooled -1.24 [95% -2.33, -0.15] (flip17-19).
    $settings.VICTORY_CARD_DIRTY_QUEUE = '1'
    # avatarmanz renderer port 6 (faults and refreshes share the guards' lock, a claim per 64 KiB block): in-run flip
    # -3.59 ms [95% -4.39, -2.85] (bench flip20, Series X, ~9.1k draws, 2026-11-27). PORT_GUARD_PLAN was noise: off.
    $settings.VICTORY_PORT_GUARD = '1'
    # avatarmanz renderer port 7 (heap records asked for at the title's submit, journal in 64 locked parts): -1.25 ms
    # [95% -1.75, -0.64] (flip20). avatarmanz c83e54c80 (ranges asked ahead found by halving): -1.52 [-3.15, -0.11].
    $settings.VICTORY_PORT_JOURNAL = '1'
    $settings.VICTORY_ASK_HALVING = '1'
    # avatarmanz renderer port 5 (shaders read constant buffers as raw bytes from our copies, ~12k fills a frame gone):
    # fixed the black sun and the lighting/shadows on NVIDIA (user, Series X run CBV_ON1, 2026-11-27); fps about even.
    $settings.VICTORY_PORT_CBV = '1'
    # Grimkaaah f2586ef4d reaper (landed lists recycled, ~1.46M retired objects a second dropped on a thread of their own)
    # and VInAMD's upload queue: in-run on minus off -1.44 ms [95% -3.52, 1.02] and -1.41 [-2.91, 0.09], both leaning faster
    # (bench flip26, Series X pinned deck, ~8.3k draws, 2026-11-27); on at the user's word.
    $settings.VICTORY_REAPER = '1'
    $settings.VICTORY_UP_QUEUE = '1'
    # In-run flips (bench flip27, Series X pinned deck, DLSS on, ~7.4k draws, ~18.5 fps, 2026-11-27), on minus off:
    # VI-BR-PORT ray-only pass skip (bvh skinning, hair, ActivateRays; builder off, rays miss) -1.58 ms [95% -2.37, -0.80];
    # soldsawn/ka1qux refresh compare -0.28 [-0.80, 0.26] and, on top of it, wide compare -1.13 [-1.87, -0.34].
    # Off, measured: lazy copy-back (2 fps: ~490 ms frames), the 13 'neutral' switches together (+6.1/+8.5 ms), fresh
    # lists, batch reuse, needed wakes, heap sync first/at submit (all within +-0.35 ms).
    $settings.VICTORY_RAY_ONLY_SKIP = '1'
    $settings.VICTORY_REFRESH_COMPARE = '1'; $settings.VICTORY_WIDE_COMPARE = '1'
    # rays whose hit shading is dropped (builder off) report misses: the title's sky path shades them. 'all': the
    # reflection, screen-probe, gather and shadow traces (stale probe light was the lower-screen smear, smear1/2).
    if (-not $RayTracing) { $settings.VICTORY_RT_HIT_FALLBACK = 'all' }
    # (VICTORY_FPS stays off: its overlay crashes NVIDIA's driver, 2026-11-26.)
}
if ($Dlss -ne 'off') {
    # pepezin-ai/foxhound DLSS SR port (Streamline, renderer 7 on Series X); upscaler-check --device passed on the 5070 Ti
    # (DLSS 310.9.16, quality 2560x1440 -> 3840x2160, 2026-11-27).
    $settings.VICTORY_DLSS = '1'; $settings.VICTORY_DLSS_MODE = $Dlss; $settings.VICTORY_STREAMLINE_DIR = $StreamlineDir
}
if ($RayTracing) { $settings.VICTORY_BVH_BUILDER = '1' } else { $settings.VICTORY_SKIP_PIPELINES = '049459e0c78e0d50' }
if ($Console -eq 'series-x') {
    # Series X needs more than 16 GB without these: the base build died after ~2 min (visual batch x-base); with them
    # it runs (x-vram 11.6 fps/10.3k draws; flip20-23 ~14-15.7 fps/8.4k). None costs measurable fps (flip21 in-run:
    # copy levels -0.71, retry deadlines +0.12, headroom spares +0.17, idle reclaim +0.50 ms, all within noise).
    # Unmap eviction stays off (~200 ms/s of sweeps for ~3 MB freed, allon-x).
    $settings.VICTORY_TEXTURE_COPY_LEVELS = '1'; $settings.VICTORY_TEXTURE_RETRY_DEADLINES = '1'
    $settings.VICTORY_POOL_HEADROOM_SPARES = '1'; $settings.VICTORY_IDLE_MEMORY_PRESSURE = '1'
    $settings.VICTORY_PLACED_VIEW_KEYS = '1'; $settings.VICTORY_OWNERLESS_VIEWS = '1048576'
    $settings.VICTORY_POOL_SMALL = '1'; $settings.VICTORY_TEXTURE_DROP_MIPS = '1'
}
foreach ($k in $More.Keys) { $settings[$k] = $More[$k] }

$victory = Join-Path $PSScriptRoot "..\target\$Build\victory.exe"
if (-not (Test-Path $victory)) { Write-Host "No $victory. Build it first (README.md)."; return }
if (-not (Test-Path $Exe)) { Write-Host "No $Exe."; return }
# (Other settings left over in this window go; where your files are stays.)
$paths = 'VICTORY_CONFIG', 'VICTORY_GAME_DIR', 'VICTORY_CACHE_DIR', 'VICTORY_DATA_DIR'
Get-ChildItem Env:VICTORY_* | Where-Object { $_.Name -notin $paths } | ForEach-Object { Remove-Item "Env:$($_.Name)" }
foreach ($k in $settings.Keys) { Set-Item "Env:$k" $settings[$k] }
$Exe = (Resolve-Path $Exe).Path
Push-Location (Join-Path $PSScriptRoot '..')   # victory.toml is looked for here
try { & $victory run $Exe --execute --console $Console } finally { Pop-Location }
