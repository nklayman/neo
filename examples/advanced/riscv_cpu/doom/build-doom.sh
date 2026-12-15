#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
FW_DIR="$SCRIPT_DIR/firmware"
BUILD_DIR="$SCRIPT_DIR/build"
OBJ_DIR="$BUILD_DIR/obj"

DOOMGENERIC_COMMIT="e257a09527062bfb986b6e5e0780839b6cbd5b71"
DOOMGENERIC_DIR="${DOOMGENERIC_DIR:-/home/dev/.cache/doomgeneric/doomgeneric}"

if [[ ! -f "$DOOMGENERIC_DIR/d_main.c" ]]; then
    CACHE_REPO="${XDG_CACHE_HOME:-$HOME/.cache}/doomgeneric"
    if [[ ! -f "$CACHE_REPO/doomgeneric/d_main.c" ]]; then
        echo "[build-doom] Fetching ozkl/doomgeneric ($DOOMGENERIC_COMMIT) into $CACHE_REPO..."
        git clone --depth 1 https://github.com/ozkl/doomgeneric.git "$CACHE_REPO"
        git -C "$CACHE_REPO" fetch --depth 1 origin "$DOOMGENERIC_COMMIT" || true
        git -C "$CACHE_REPO" checkout "$DOOMGENERIC_COMMIT" || true
    fi
    DOOMGENERIC_DIR="$CACHE_REPO/doomgeneric"
fi

CC="${CC:-clang-22}"
LD="${LD:-ld.lld-22}"
OBJCOPY="${OBJCOPY:-llvm-objcopy-22}"
OBJDUMP="${OBJDUMP:-llvm-objdump-22}"

mkdir -p "$OBJ_DIR"

COMMON_FLAGS=(
    --target=riscv32-unknown-elf
    -march=rv32im
    -mabi=ilp32
    -mstrict-align
    -ffreestanding
    -nostdlib
    -nostdinc
    -fno-builtin
    -fno-stack-protector
    -fno-pic
    -fno-pie
    -fno-common
    -ffunction-sections
    -fdata-sections
    -O3
    -DNORMALUNIX
    -DLINUX
    -DDOOMGENERIC_RESX=320
    -DDOOMGENERIC_RESY=200
    -DCMAP256
    -I"$FW_DIR"
    -I"$FW_DIR/include"
    -I"$DOOMGENERIC_DIR"
)

DOOM_SRCS=(
    dummy.c am_map.c doomdef.c doomstat.c dstrings.c d_event.c d_items.c
    d_iwad.c d_loop.c d_main.c d_mode.c d_net.c f_finale.c f_wipe.c g_game.c
    hu_lib.c hu_stuff.c info.c i_cdmus.c i_endoom.c i_joystick.c i_scale.c
    i_sound.c i_system.c i_timer.c i_input.c memio.c m_argv.c m_bbox.c
    m_cheat.c m_config.c m_controls.c m_fixed.c m_menu.c m_misc.c m_random.c
    p_ceilng.c p_doors.c p_enemy.c p_floor.c p_inter.c p_lights.c p_map.c
    p_maputl.c p_mobj.c p_plats.c p_pspr.c p_saveg.c p_setup.c p_sight.c
    p_spec.c p_switch.c p_telept.c p_tick.c p_user.c r_bsp.c r_data.c r_draw.c
    r_main.c r_plane.c r_segs.c r_sky.c r_things.c sha1.c sounds.c statdump.c
    st_lib.c st_stuff.c tables.c v_video.c wi_stuff.c w_checksum.c
    w_file.c w_main.c w_wad.c z_zone.c
)

FW_SRCS=(
    libc_min.c
    i_video_neo.c
    w_file_stdc_neo.c
    s_sound_neo.c
    doomgeneric_neo.c
)

OBJS=()

echo "[build-doom] Compiling crt0.S..."
"$CC" --target=riscv32-unknown-elf -march=rv32im -mabi=ilp32 -c "$FW_DIR/crt0.S" -o "$OBJ_DIR/crt0.o"
OBJS+=("$OBJ_DIR/crt0.o")

JOBS="${JOBS:-$(nproc 2>/dev/null || echo 4)}"
running=0

compile_one() {
    local src="$1"
    local obj="$2"
    shift 2
    "$CC" "${COMMON_FLAGS[@]}" "$@" -c "$src" -o "$obj"
}

echo "[build-doom] Compiling firmware + doomgeneric (${#FW_SRCS[@]} + ${#DOOM_SRCS[@]} files, -j$JOBS)..."

for f in "${FW_SRCS[@]}"; do
    obj="$OBJ_DIR/${f%.c}.o"
    OBJS+=("$obj")
    compile_one "$FW_DIR/$f" "$obj" -Wall -Wextra &
    running=$((running + 1))
    if (( running >= JOBS )); then
        wait -n
        running=$((running - 1))
    fi
done

for f in "${DOOM_SRCS[@]}"; do
    obj="$OBJ_DIR/${f%.c}.o"
    OBJS+=("$obj")
    compile_one "$DOOMGENERIC_DIR/$f" "$obj" -w &
    running=$((running + 1))
    if (( running >= JOBS )); then
        wait -n
        running=$((running - 1))
    fi
done

wait

echo "[build-doom] Linking doom.elf..."
"$LD" -m elf32lriscv --gc-sections -T "$FW_DIR/link.ld" \
    -Map="$BUILD_DIR/doom.map" \
    -o "$BUILD_DIR/doom.elf" \
    "${OBJS[@]}"

echo "[build-doom] Extracting flat binary doom.bin..."
"$OBJCOPY" -O binary "$BUILD_DIR/doom.elf" "$BUILD_DIR/doom.bin"

BIN_SIZE=$(stat -c%s "$BUILD_DIR/doom.bin")
GZ_SIZE=$(gzip -9 -c "$BUILD_DIR/doom.bin" | wc -c)
echo "[build-doom] Success!"
echo "  doom.elf : $BUILD_DIR/doom.elf"
echo "  doom.bin : $BUILD_DIR/doom.bin ($BIN_SIZE bytes, $GZ_SIZE bytes gzipped)"
