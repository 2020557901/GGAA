//! Prepare the verified Series X build's output and FidelityFX route.
//! The checked image changes come from VIctory's native_1440p implementation
//! and DexNom's prepare_fsr_4k. Only the cached copy is modified.

use anyhow::{Context, Result, ensure};
use victory_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};
use victory_hle::streamline::Mode;
use victory_loader::PreparedImage;

pub(super) const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const TEMPORAL_SCALE: u32 = 0x028f_1e7e;
const RENDERER_SELECTION: u32 = 0x007e_9421;
const STOCK_RENDERER_SELECTION: &str = "f0633abf37df17124108b1e37be64645bd4b2412b0524c2f89334f22bd948464";
const UPSCALER_SIZING: u32 = 0x028e_f69a;
const STOCK_UPSCALER_SIZING: &str = "2ae2ac102d12ca003cb218413ef018e4dba68fc2003654a30c1743e13a820ffd";
const NATIVE_LOAD: u32 = 0x028e_f6a8;
const STOCK_NATIVE_LOAD: &str = "2579c24601d173b086a8136edf54ffd82720e6bf186f9139274bb09a45ddadf5";
const SCALED_LOAD: u32 = 0x028e_f6b2;
const STOCK_SCALED_LOAD: &str = "e218882c95d2e16163a409d55b3451519414eb87c4d6220785dc09852d4e14f4";
const UPSCALER_SCALE: u32 = 0x0615_d95c;

/// Apply the verified renderer and scene-scale changes for this DLSS preset.
pub(super) fn prepare_upscaler(image: &mut PreparedImage, mode: Mode) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the Series X upscaler path requires the verified 1.0.2.1 executable"
    );
    ensure!(same(&field::<8>(image, RENDERER_SELECTION)?[..], STOCK_RENDERER_SELECTION), "unexpected renderer selection");
    ensure!(same(&field::<14>(image, UPSCALER_SIZING)?[..], STOCK_UPSCALER_SIZING), "unexpected upscaler render size selection");
    ensure!(same(&field::<10>(image, NATIVE_LOAD)?[..], STOCK_NATIVE_LOAD), "unexpected upscaler native scale load");
    ensure!(same(&field::<8>(image, SCALED_LOAD)?[..], STOCK_SCALED_LOAD), "unexpected upscaler scaled load");
    ensure!(*field::<4>(image, UPSCALER_SCALE)? == (2.0f32 / 3.0).to_le_bytes(), "unexpected upscaler scale");
    let temporal = f32::from_le_bytes(*field::<4>(image, TEMPORAL_SCALE)?);
    ensure!(
        temporal == 2.0 / 3.0,
        "unexpected Series X temporal scene scale {temporal}"
    );
    // Renderer 7 every time it is asked (the console check has run).
    *field::<8>(image, RENDERER_SELECTION)? = [0xb8, 7, 0, 0, 0, 0x90, 0x90, 0x90];
    // `mov eax, mode; mov [r14+0x90], eax; jmp scaled`.
    *field::<14>(image, UPSCALER_SIZING)? = [0xb8, mode.ffx_mode(), 0, 0, 0, 0x41, 0x89, 0x86, 0x90, 0, 0, 0, 0xeb, 0x0a];
    if mode != Mode::Quality {
        // The jump leaves the native branch unreached: its load's operand
        // becomes a literal of ours, which the scaled branch loads.
        let literal = NATIVE_LOAD + 4;
        *field::<4>(image, literal)? = mode.scale().to_le_bytes();
        let displacement = literal as i32 - (SCALED_LOAD as i32 + 8);
        *field::<4>(image, SCALED_LOAD + 4)? = displacement.to_le_bytes();
    }
    *field::<4>(image, TEMPORAL_SCALE)? = mode.scale().to_le_bytes();
    Ok(())
}

pub(super) const OUTPUT_WIDTH: u32 = 2560;
pub(super) const OUTPUT_HEIGHT: u32 = 1440;

/// Prepare a 1440p output with the legacy 4K UI canvas. The stock temporal
/// scale is kept for the game's own upscaler, or set by `prepare_upscaler` for DLSS.
pub(super) fn prepare_output(image: &mut PreparedImage) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "1440p output requires the verified Series X 1.0.2.1 executable"
    );
    ensure!(same(field::<16>(image, SDR_MODE)?, STOCK_SDR_MODE), "unexpected Series X SDR mode");
    ensure!(*field::<5>(image, UI_POOL)? == [0xb9, 0, 0, 0, 4], "unexpected Series X UI pool size");
    ensure!(same(field::<SETTINGS_COPY_LEN>(image, SETTINGS_COPY)?, STOCK_SETTINGS_COPY), "unexpected settings copy");
    ensure!(field::<SETTINGS_CAVE_LEN>(image, SETTINGS_CAVE)?.iter().all(|&b| b == 0xcc), "settings cave is not free padding");

    let legacy = ui_surface_bytes(LEGACY_UI_WIDTH, LEGACY_UI_HEIGHT)?;
    let output = ui_surface_bytes(OUTPUT_WIDTH, OUTPUT_HEIGHT)?;
    let pool_size = u32::try_from((2 * legacy + 2 * output).next_multiple_of(2 << 20))?;
    let cave = settings_cave_bytes()?;
    let copy = settings_copy_bytes()?;
    field::<5>(image, UI_POOL)?[1..].copy_from_slice(&pool_size.to_le_bytes());
    field::<SETTINGS_CAVE_LEN>(image, SETTINGS_CAVE)?[..cave.len()].copy_from_slice(&cave);
    *field::<SETTINGS_COPY_LEN>(image, SETTINGS_COPY)? = copy;
    Ok(())
}

// Output settings and UI layout from DexNom's 1440p path via VIctory-NVIDIA (GPL-3.0-or-later).
const SDR_MODE: u32 = 0x0615_c100;
const STOCK_SDR_MODE: &str = "abfb5438d8153b6a0b8d08f33f4f0066e5383925b55aacc5f669131f3f51d4cf";
const LEGACY_UI_WIDTH: u32 = 3840;
const LEGACY_UI_HEIGHT: u32 = 2160;
/// The UI memory pool's size in the UI setup at `0x247AD10`: `mov ecx,
/// 0x4000000`, the Series X value (Series S: `0x5200000`, picked by
/// `cmovne` on the title's Series S check).
const UI_POOL: u32 = 0x0247_ad4a;
/// The settings collection's copy (`0x1D70750`), which every settings store
/// goes through (the init's apply, the runtime updates, the backups): its
/// last store of the video block and the `vzeroupper` after it (11 bytes).
/// The video settings start at collection `+0x450`, so the legacy UI flag is
/// at `+0x638` (settings `+0x1E8`, byte), the legacy UI size at
/// `+0x63C/+0x640` (`+0x1EC/+0x1F0`) and the output size at `+0x654/+0x658`
/// (`+0x204/+0x208`).
const SETTINGS_COPY: u32 = 0x01d7_0b98;
const STOCK_SETTINGS_COPY: &str = "9d8829e6720f7624fd7004b8905ccfd6e1d9c6610ec186100f8350e091344038";
const SETTINGS_COPY_LEN: usize = 11;
/// Padding (`int3`, 60 bytes from `0x55FF284`) between two functions, inside
/// the mapped code.
const SETTINGS_CAVE: u32 = 0x055f_f285;
const SETTINGS_CAVE_LEN: usize = 59;

/// Our code for the cave: the copy's store (as `vmovdqu`, the same store),
/// then the three settings as Series S has them, with a 2560x1440 output, and
/// the jump back after the patched site.
fn settings_cave_bytes() -> Result<Vec<u8>> {
    let pair = |w: u32, h: u32| (u64::from(h) << 32 | u64::from(w)).to_le_bytes();
    let mut cave = Vec::with_capacity(SETTINGS_CAVE_LEN);
    cave.extend_from_slice(&[0xc5, 0xfe, 0x7f, 0x86, 0x38, 0x06, 0, 0]); // vmovdqu [rsi+0x638], ymm0
    cave.extend_from_slice(&[0xc6, 0x86, 0x38, 0x06, 0, 0, 0x01]); // mov byte [rsi+0x638], 1
    cave.extend_from_slice(&[0x48, 0xb8]); // mov rax, legacy size
    cave.extend_from_slice(&pair(LEGACY_UI_WIDTH, LEGACY_UI_HEIGHT));
    cave.extend_from_slice(&[0x48, 0x89, 0x86, 0x3c, 0x06, 0, 0]); // mov [rsi+0x63c], rax
    cave.extend_from_slice(&[0x48, 0xb8]); // mov rax, output size
    cave.extend_from_slice(&pair(OUTPUT_WIDTH, OUTPUT_HEIGHT));
    cave.extend_from_slice(&[0x48, 0x89, 0x86, 0x54, 0x06, 0, 0]); // mov [rsi+0x654], rax
    cave.extend_from_slice(&[0xc5, 0xf8, 0x77]); // vzeroupper
    let back = i64::from(SETTINGS_COPY) + SETTINGS_COPY_LEN as i64 - (i64::from(SETTINGS_CAVE) + cave.len() as i64 + 5);
    cave.push(0xe9); // jmp back
    cave.extend_from_slice(&i32::try_from(back)?.to_le_bytes());
    ensure!(cave.len() <= SETTINGS_CAVE_LEN, "settings cave code too long");
    Ok(cave)
}

/// `jmp cave` and NOPs over the copy's last store.
fn settings_copy_bytes() -> Result<[u8; SETTINGS_COPY_LEN]> {
    let mut site = [0x90; SETTINGS_COPY_LEN];
    site[0] = 0xe9;
    let to = i64::from(SETTINGS_CAVE) - (i64::from(SETTINGS_COPY) + 5);
    site[1..5].copy_from_slice(&i32::try_from(to)?.to_le_bytes());
    Ok(site)
}

/// Bytes of one 64 KiB-aligned, 64 KiB-tiled RGBA8 UI surface.
fn ui_surface_bytes(width: u32, height: u32) -> Result<u64> {
    let texture = Texture::new(&TextureDesc {
        dimension: Dimension::Tex2d,
        width,
        height,
        depth_or_array: 1,
        mips: 1,
        format: 28,
        samples: 1,
        swizzle: Swizzle::SW_64KB_D_X,
    })
    .map_err(|error| anyhow::anyhow!("UI surface layout ({width}x{height}): {error:?}"))?;
    Ok(texture.size.next_multiple_of(64 * 1024))
}

fn same(bytes: &[u8], hash: &str) -> bool {
    blake3::hash(bytes).to_hex().as_str() == hash
}

fn field<const N: usize>(image: &mut PreparedImage, rva: u32) -> Result<&mut [u8; N]> {
    let offset = image.info.rva_to_file_offset(rva).context("display profile field missing")? as usize;
    image
        .bytes
        .get_mut(offset..offset + N)
        .context("incomplete display profile field")?
        .try_into()
        .context("invalid display profile field length")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_settings_keep_the_legacy_ui_and_write_1440p() {
        let cave = settings_cave_bytes().unwrap();
        assert!(cave.len() <= SETTINGS_CAVE_LEN);
        let size_at = |offset| {
            [
                u32::from_le_bytes(cave[offset..offset + 4].try_into().unwrap()),
                u32::from_le_bytes(cave[offset + 4..offset + 8].try_into().unwrap()),
            ]
        };
        assert_eq!(size_at(17), [3840, 2160]);
        assert_eq!(size_at(34), [2560, 1440]);
        let disp = i32::from_le_bytes(cave[cave.len() - 4..].try_into().unwrap());
        assert_eq!((SETTINGS_CAVE + cave.len() as u32).wrapping_add_signed(disp), SETTINGS_COPY + SETTINGS_COPY_LEN as u32);
    }

    #[test]
    fn retail_1440p_output_composes_with_each_dlss_mode() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else { return };
        let stock = std::fs::read(path).unwrap();
        let mut output = victory_loader::prepare(&stock).unwrap();
        prepare_output(&mut output).unwrap();
        assert_eq!(*field::<5>(&mut output, UI_POOL).unwrap(), [0xb9, 0, 0, 0xe0, 0x05]);
        assert_eq!(*field::<4>(&mut output, TEMPORAL_SCALE).unwrap(), (2.0f32 / 3.0).to_le_bytes());
        assert_eq!(*field::<SETTINGS_COPY_LEN>(&mut output, SETTINGS_COPY).unwrap(), settings_copy_bytes().unwrap());
        assert!(prepare_output(&mut output).is_err());

        for mode in [Mode::Quality, Mode::Balanced, Mode::Performance, Mode::Dlaa] {
            let mut with_dlss = output.clone();
            prepare_upscaler(&mut with_dlss, mode).unwrap();
            assert_eq!(*field::<4>(&mut with_dlss, TEMPORAL_SCALE).unwrap(), mode.scale().to_le_bytes());
            assert_eq!(*field::<SETTINGS_COPY_LEN>(&mut with_dlss, SETTINGS_COPY).unwrap(), settings_copy_bytes().unwrap());
            assert_eq!(*field::<5>(&mut with_dlss, UI_POOL).unwrap(), [0xb9, 0, 0, 0xe0, 0x05]);
        }
    }
}
