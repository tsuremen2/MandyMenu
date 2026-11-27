# Picture-only port preset. Dot-sourcing defines data; it does not launch anything.
# Source: Proudnoob4/VIctory-NVIDIA nvidia-hybrid-v2 at 2dea82921.
# Pass $ProudPicture as -More to your existing launcher when YOU perform visual A/B.
# This preserves the fork's no-pairs setting and its 14-program cascade workaround.
$ProudPicture = @{
    VICTORY_NAN_SCRUB = '1'
    VICTORY_AMBIENT_MOST = '2'
    VICTORY_VIDEO_PLANES = '1'
    VICTORY_PIPELINE_WAIT_ONCE = '1'
    VICTORY_TARGET_VARIANTS = '1'
    VICTORY_CONSTANT_MARKS = '1'
    VICTORY_BVH_MISS = '1'
    VICTORY_AMBIENT_REFLECT_PROUD = '1'
    VICTORY_WAVE_RECOVERY = '1'
    VICTORY_CASCADE_EXACT = '1'
    VICTORY_GROUP_SYNC = 'auto'
    VICTORY_LDS_HAZARDS = '1'
    VICTORY_LDS_FLAGS = '1'
    VICTORY_SPLIT_LDS_COALESCE = '1'
    VICTORY_EARLY_DEPTH = '1'
    VICTORY_CARD_COMPARE_SEPARATE = '1'
    VICTORY_AMBIENT_DEPTH_SRV = '1'

    # Existing controls needed by the picture passes; no CPU speed ports.
    VICTORY_AMBIENT = '0.8'
    VICTORY_AMBIENT_AIR = '1.5'
    VICTORY_AMBIENT_REFLECT = '0.5'
    VICTORY_PIPELINE_WAIT_MS = '10000'
    VICTORY_DYNAMIC_SLOTS = '524288'
    VICTORY_COMPOSE = '1'
    VICTORY_WAVE_PAIRS = '0'
    VICTORY_WAVE_DEEP_SKIPS_NOT = '191ecaed66eea3b1,be6ce5d849d51127,ab5455fc6abb804f,922e1d0ee1e19a85,d7db57731ada919b,65de113e23fa4fdd,804b342cb4b9d1e9,31d703207b51549a,466ec41d3f9d24c0,56f3bf2d9388e5a7,240cb516c1af0bc3,1d44a723bdebbf27,b4b0427232707598,abd7a22106898c66'
    # The launcher's -More REPLACES this setting; explicitly retain our existing skip.
    VICTORY_SKIP_PIPELINES = (((Get-Content (Join-Path $PSScriptRoot 'proud-picture-rt-off-hashes.txt') -Raw).Trim()) + ',049459e0c78e0d50')
}

# Separate cascade experiment: allow the exact deep form on the 14 programs.
# The main preset keeps the workaround. This clone changes only that exclusion.
$ProudPictureCascadeProbe = $ProudPicture.Clone()
$ProudPictureCascadeProbe.VICTORY_WAVE_DEEP_SKIPS_NOT = ''
