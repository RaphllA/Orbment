use super::model::{CollageItem, Document, LayoutMode};
use anyhow::{Context, Result, bail, ensure};
use image::{ImageFormat, ImageReader, Limits, RgbaImage, imageops::FilterType};
use orbment_core::config::atomic_write;
use orbment_vision::CapturedImage;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Cursor,
    path::Path,
    sync::Arc,
};

const PROJECT_MAGIC: &[u8; 8] = b"ORBCOL01";
const PROJECT_VERSION: u32 = 1;
const MAX_META_BYTES: usize = 4 * 1024 * 1024;
const MAX_ITEMS: usize = 256;
const MAX_ASSET_PNG_BYTES: usize = 64 * 1024 * 1024;
const MAX_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
const MAX_EXPORT_PIXELS: u64 = 64_000_000;
const MAX_EXPORT_EDGE: u32 = 24_000;

#[derive(Serialize, Deserialize)]
struct ProjectMeta {
    version: u32,
    mode: LayoutMode,
    natural_sizing: bool,
    selected: Option<u64>,
    next_id: u64,
    items: Vec<CollageItem>,
}

pub(super) struct LoadedProject {
    pub doc: Document,
    pub assets: HashMap<u64, Arc<CapturedImage>>,
}

/// Decodes an external image file into sanitized BGRA pixels only (strips EXIF/path metadata).
pub(super) fn load_image_file(path: &Path) -> Result<CapturedImage> {
    let mut reader = ImageReader::open(path)
        .with_context(|| format!("无法打开图片文件：{}", path.display()))?
        .with_guessed_format()
        .context("无法识别图片格式")?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    let rgba = reader.decode().context("解码图片失败")?.into_rgba8();
    CapturedImage::from_rgba(rgba.width(), rgba.height(), rgba.into_raw())
}

fn decode_png_bytes(bytes: &[u8]) -> Result<CapturedImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    let rgba = reader
        .decode()
        .context("解码工程内嵌 PNG 失败")?
        .into_rgba8();
    CapturedImage::from_rgba(rgba.width(), rgba.height(), rgba.into_raw())
}

/// Serializes the collage layout + sanitized PNG pixel payloads into a single portable binary blob.
pub(super) fn encode_project(
    doc: &Document,
    assets: &HashMap<u64, Arc<CapturedImage>>,
) -> Result<Vec<u8>> {
    ensure!(doc.items.len() <= MAX_ITEMS, "单工程图片数量超过上限");
    let meta = ProjectMeta {
        version: PROJECT_VERSION,
        mode: doc.mode,
        natural_sizing: doc.natural_sizing,
        selected: doc.selected,
        next_id: doc.next_id,
        items: doc.items.clone(),
    };
    let meta_json = serde_json::to_vec(&meta).context("序列化工程元数据失败")?;
    let meta_len = u32::try_from(meta_json.len()).context("工程元数据超过长度上限")?;

    let mut out = Vec::with_capacity(PROJECT_MAGIC.len() + 4 + meta_json.len());
    out.extend_from_slice(PROJECT_MAGIC);
    out.extend_from_slice(&meta_len.to_le_bytes());
    out.extend_from_slice(&meta_json);
    for item in &doc.items {
        let image = assets.get(&item.id).context("工程缺少原图")?;
        let png = image.png_bytes()?;
        ensure!(
            !png.is_empty() && png.len() <= MAX_ASSET_PNG_BYTES,
            "单张图片 PNG 数据超过限制"
        );
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&png);
    }
    Ok(out)
}

pub(super) fn decode_project(bytes: &[u8]) -> Result<LoadedProject> {
    ensure!(
        bytes.len() >= PROJECT_MAGIC.len() + 4 && &bytes[..8] == PROJECT_MAGIC,
        "不是有效的 Orbment 拼图工程文件"
    );
    let mut pos = 8;
    let meta_len = read_u32(bytes, &mut pos)? as usize;
    ensure!(
        meta_len > 0 && meta_len <= MAX_META_BYTES && pos + meta_len <= bytes.len(),
        "工程元数据长度无效"
    );
    let mut meta: ProjectMeta =
        serde_json::from_slice(&bytes[pos..pos + meta_len]).context("解析工程元数据失败")?;
    pos += meta_len;
    ensure!(meta.version == PROJECT_VERSION, "不支持的拼图工程版本");
    ensure!(meta.items.len() <= MAX_ITEMS, "工程包含的图片数量过多");

    let mut seen_ids = HashSet::with_capacity(meta.items.len());
    let mut assets = HashMap::with_capacity(meta.items.len());
    let mut max_id = 0u64;
    for item in &mut meta.items {
        ensure!(
            item.id > 0 && seen_ids.insert(item.id),
            "工程中存在重复图片 ID"
        );
        max_id = max_id.max(item.id).max(item.z);
        let png_len = read_u32(bytes, &mut pos)? as usize;
        ensure!(
            png_len > 0 && png_len <= MAX_ASSET_PNG_BYTES && pos + png_len <= bytes.len(),
            "工程内嵌图片数据不完整"
        );
        let image = decode_png_bytes(&bytes[pos..pos + png_len])?;
        pos += png_len;
        item.width = image.width;
        item.height = image.height;
        item.clamp_geometry();
        assets.insert(item.id, Arc::new(image));
    }
    ensure!(pos == bytes.len(), "工程文件尾部包含异常数据");

    let selected = meta
        .selected
        .filter(|id| seen_ids.contains(id))
        .or_else(|| meta.items.last().map(|item| item.id));
    let doc = Document {
        mode: meta.mode,
        natural_sizing: meta.natural_sizing,
        selected,
        next_id: meta.next_id.max(max_id + 1),
        items: meta.items,
    };
    Ok(LoadedProject { doc, assets })
}

pub(super) fn save_project_file(
    path: &Path,
    doc: &Document,
    assets: &HashMap<u64, Arc<CapturedImage>>,
) -> Result<()> {
    let bytes = encode_project(doc, assets)?;
    atomic_write(path, &bytes)
}

pub(super) fn load_project_file(path: &Path) -> Result<LoadedProject> {
    let bytes = fs::read(path).with_context(|| format!("无法读取工程文件：{}", path.display()))?;
    decode_project(&bytes)
}

fn read_u32(bytes: &[u8], pos: &mut usize) -> Result<u32> {
    let end = pos.checked_add(4).context("工程文件长度溢出")?;
    if end > bytes.len() {
        bail!("工程文件已截断");
    }
    let value = u32::from_le_bytes(bytes[*pos..end].try_into().unwrap());
    *pos = end;
    Ok(value)
}

/// Renders the full-resolution collage onto an opaque white BGRA canvas.
pub(super) fn render_composite(
    doc: &Document,
    assets: &HashMap<u64, Arc<CapturedImage>>,
) -> Result<CapturedImage> {
    let rects = doc.layout();
    let bounds = Document::bounds(&rects).context("画布为空，请先添加图片")?;
    let out_w = bounds.w.ceil().max(1.0) as u32;
    let out_h = bounds.h.ceil().max(1.0) as u32;
    ensure!(
        u64::from(out_w) * u64::from(out_h) <= MAX_EXPORT_PIXELS
            && out_w <= MAX_EXPORT_EDGE
            && out_h <= MAX_EXPORT_EDGE,
        "导出尺寸过大（{out_w} × {out_h} px），请适当缩小图片后再试"
    );

    let mut out = vec![255u8; out_w as usize * out_h as usize * 4];
    for rect in rects {
        let item = &doc.items[rect.index];
        let src = assets
            .get(&item.id)
            .with_context(|| format!("缺少图片像素数据（#{}）", item.id))?;
        let dst_x0 = (rect.x - bounds.x).round() as i64;
        let dst_y0 = (rect.y - bounds.y).round() as i64;
        let dst_x1 = (rect.x + rect.w - bounds.x).round() as i64;
        let dst_y1 = (rect.y + rect.h - bounds.y).round() as i64;
        let dst_w = (dst_x1 - dst_x0).max(1) as u32;
        let dst_h = (dst_y1 - dst_y0).max(1) as u32;

        let crop_x = item.crop_l.min(src.width.saturating_sub(1));
        let crop_y = item.crop_t.min(src.height.saturating_sub(1));
        let crop_w = item.cropped_w().min(src.width - crop_x).max(1);
        let crop_h = item.cropped_h().min(src.height - crop_y).max(1);

        if dst_w == crop_w && dst_h == crop_h {
            blit_bgra(
                &mut out,
                out_w,
                out_h,
                dst_x0,
                dst_y0,
                &src.pixels,
                src.width,
                crop_x,
                crop_y,
                crop_w,
                crop_h,
            );
        } else {
            let mut sub_rgba = Vec::with_capacity(crop_w as usize * crop_h as usize * 4);
            for row in crop_y..crop_y + crop_h {
                let start = (row as usize * src.width as usize + crop_x as usize) * 4;
                let slice = &src.pixels[start..start + crop_w as usize * 4];
                for px in slice.as_chunks::<4>().0 {
                    sub_rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                }
            }
            let sub =
                RgbaImage::from_raw(crop_w, crop_h, sub_rgba).context("构建裁剪图像缓冲失败")?;
            let resized = image::imageops::resize(&sub, dst_w, dst_h, FilterType::CatmullRom);
            blit_rgba_to_bgra(
                &mut out,
                out_w,
                out_h,
                dst_x0,
                dst_y0,
                resized.as_raw(),
                dst_w,
                dst_h,
            );
        }
    }

    Ok(CapturedImage {
        width: out_w,
        height: out_h,
        pixels: out,
    })
}

#[allow(clippy::too_many_arguments)]
fn blit_bgra(
    dst: &mut [u8],
    dst_stride_w: u32,
    dst_h: u32,
    dst_x: i64,
    dst_y: i64,
    src: &[u8],
    src_stride_w: u32,
    src_x: u32,
    src_y: u32,
    w: u32,
    h: u32,
) {
    let x_start = (-dst_x).max(0) as u32;
    let y_start = (-dst_y).max(0) as u32;
    let x_end = w.min((dst_stride_w as i64 - dst_x).max(0) as u32);
    let y_end = h.min((dst_h as i64 - dst_y).max(0) as u32);
    if x_start >= x_end || y_start >= y_end {
        return;
    }
    let copy_cols = (x_end - x_start) as usize;
    for row in y_start..y_end {
        let sy = (src_y + row) as usize;
        let dy = (dst_y + row as i64) as usize;
        let sx = (src_x + x_start) as usize;
        let dx = (dst_x + x_start as i64) as usize;
        let s_off = (sy * src_stride_w as usize + sx) * 4;
        let d_off = (dy * dst_stride_w as usize + dx) * 4;
        let s_row = &src[s_off..s_off + copy_cols * 4];
        let d_row = &mut dst[d_off..d_off + copy_cols * 4];
        for (sp, dp) in s_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(d_row.as_chunks_mut::<4>().0)
        {
            blend_bgra_over_opaque(dp, sp[0], sp[1], sp[2], sp[3]);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_rgba_to_bgra(
    dst: &mut [u8],
    dst_stride_w: u32,
    dst_h: u32,
    dst_x: i64,
    dst_y: i64,
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
) {
    let x_start = (-dst_x).max(0) as u32;
    let y_start = (-dst_y).max(0) as u32;
    let x_end = src_w.min((dst_stride_w as i64 - dst_x).max(0) as u32);
    let y_end = src_h.min((dst_h as i64 - dst_y).max(0) as u32);
    if x_start >= x_end || y_start >= y_end {
        return;
    }
    let copy_cols = (x_end - x_start) as usize;
    for row in y_start..y_end {
        let sy = row as usize;
        let dy = (dst_y + row as i64) as usize;
        let sx = x_start as usize;
        let dx = (dst_x + x_start as i64) as usize;
        let s_off = (sy * src_w as usize + sx) * 4;
        let d_off = (dy * dst_stride_w as usize + dx) * 4;
        let s_row = &src_rgba[s_off..s_off + copy_cols * 4];
        let d_row = &mut dst[d_off..d_off + copy_cols * 4];
        for (sp, dp) in s_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(d_row.as_chunks_mut::<4>().0)
        {
            blend_bgra_over_opaque(dp, sp[2], sp[1], sp[0], sp[3]);
        }
    }
}

#[inline]
fn blend_bgra_over_opaque(dp: &mut [u8], b: u8, g: u8, r: u8, a: u8) {
    if a == 255 {
        dp[0] = b;
        dp[1] = g;
        dp[2] = r;
        dp[3] = 255;
    } else if a > 0 {
        let sa = u16::from(a);
        let inv = 255 - sa;
        dp[0] = ((u16::from(b) * sa + u16::from(dp[0]) * inv + 127) / 255) as u8;
        dp[1] = ((u16::from(g) * sa + u16::from(dp[1]) * inv + 127) / 255) as u8;
        dp[2] = ((u16::from(r) * sa + u16::from(dp[2]) * inv + 127) / 255) as u8;
        dp[3] = 255;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, rgba: [u8; 4]) -> CapturedImage {
        CapturedImage::from_rgba(w, h, rgba.repeat((w * h) as usize)).unwrap()
    }

    #[test]
    fn portable_project_roundtrip_preserves_layout_crops_and_pixels() -> Result<()> {
        let img1 = solid(16, 12, [200, 40, 30, 255]);
        let img2 = solid(12, 20, [20, 140, 180, 255]);
        let doc = Document {
            mode: LayoutMode::Vertical,
            natural_sizing: true,
            selected: Some(2),
            next_id: 5,
            items: vec![
                CollageItem {
                    id: 1,
                    z: 2,
                    name: "图一".into(),
                    width: 16,
                    height: 12,
                    crop_l: 2,
                    crop_r: 2,
                    crop_t: 1,
                    crop_b: 3,
                    x: 10.0,
                    y: 20.0,
                    scale: 1.5,
                },
                CollageItem {
                    id: 2,
                    z: 3,
                    name: "图二".into(),
                    width: 12,
                    height: 20,
                    crop_l: 0,
                    crop_r: 0,
                    crop_t: 4,
                    crop_b: 0,
                    x: 80.0,
                    y: 5.0,
                    scale: 0.75,
                },
            ],
        };
        let mut assets = HashMap::new();
        assets.insert(1, Arc::new(img1.clone()));
        assets.insert(2, Arc::new(img2.clone()));

        let blob = encode_project(&doc, &assets)?;
        let loaded = decode_project(&blob)?;
        assert_eq!(loaded.doc, doc);
        assert_eq!(loaded.assets[&1].pixels, img1.pixels);
        assert_eq!(loaded.assets[&2].pixels, img2.pixels);

        // Rejects truncated or tampered container.
        assert!(decode_project(&blob[..blob.len() - 4]).is_err());
        assert!(decode_project(b"NOT_ORBC").is_err());
        Ok(())
    }

    #[test]
    fn composite_respects_crops_z_order_and_stacking() -> Result<()> {
        let red = solid(10, 10, [220, 30, 30, 255]);
        let blue = solid(10, 10, [30, 60, 220, 255]);
        let mut assets = HashMap::new();
        assets.insert(1, Arc::new(red));
        assets.insert(2, Arc::new(blue));

        // Vertical stack with top crop on second image: 10x10 + 10x6 = 10x16.
        let doc = Document {
            mode: LayoutMode::Vertical,
            natural_sizing: false,
            selected: Some(1),
            next_id: 3,
            items: vec![
                CollageItem {
                    id: 1,
                    z: 1,
                    name: "红".into(),
                    width: 10,
                    height: 10,
                    crop_l: 0,
                    crop_r: 0,
                    crop_t: 0,
                    crop_b: 0,
                    x: 0.0,
                    y: 0.0,
                    scale: 1.0,
                },
                CollageItem {
                    id: 2,
                    z: 2,
                    name: "蓝".into(),
                    width: 10,
                    height: 10,
                    crop_l: 0,
                    crop_r: 0,
                    crop_t: 4,
                    crop_b: 0,
                    x: 0.0,
                    y: 0.0,
                    scale: 1.0,
                },
            ],
        };
        let rendered = render_composite(&doc, &assets)?;
        assert_eq!((rendered.width, rendered.height), (10, 16));
        let rgba = rendered.rgba();
        // Top row is red; row 12 is blue.
        assert_eq!(&rgba[0..4], &[220, 30, 30, 255]);
        let row12 = 12 * 10 * 4;
        assert_eq!(&rgba[row12..row12 + 4], &[30, 60, 220, 255]);
        Ok(())
    }
}
