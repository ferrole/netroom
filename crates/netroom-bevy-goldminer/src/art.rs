//! SVG 矢量素材：运行时用 resvg 光栅化成 bevy 纹理。
//!
//! 设计约定：
//! - 抓钩/滑轮画成**灰白色**，由 `Sprite.color` 乘色染出玩家蓝/红——
//!   高光阴影保留，一套素材两名玩家；
//! - 矿物素材带自身配色，按 `radius*2` 世界单位展示，光栅化按 2x
//!   设备像素采样保证 Retina 清晰；
//! - 背景一张 960x640 全画幅 SVG（天空/山脊/矿口木架/矿层），替代
//!   手拼色块。

use bevy::{
    asset::RenderAssetUsages,
    prelude::*,
    render::render_resource::{Extent3d, TextureDimension, TextureFormat},
};

use crate::sim::ItemKind;

/// 光栅化倍率（Retina 2x 设备像素）。
const RASTER_SCALE: u32 = 2;

// ---------- SVG 素材（viewBox 统一 0 0 W H，w/h 属性不写死，光栅化时缩放）----------

const BACKGROUND_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 960 640">
  <defs>
    <linearGradient id="sky" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="#1d2c4a"/><stop offset="1" stop-color="#3c5a8a"/>
    </linearGradient>
    <linearGradient id="dirt" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="#7d5836"/><stop offset="0.45" stop-color="#5e3f24"/><stop offset="1" stop-color="#3d2814"/>
    </linearGradient>
  </defs>
  <rect width="960" height="104" fill="url(#sky)"/>
  <circle cx="806" cy="42" r="24" fill="#ffd97a" opacity="0.95"/>
  <circle cx="806" cy="42" r="34" fill="#ffd97a" opacity="0.25"/>
  <ellipse cx="170" cy="46" rx="64" ry="13" fill="#ffffff" opacity="0.22"/>
  <ellipse cx="430" cy="66" rx="48" ry="10" fill="#ffffff" opacity="0.16"/>
  <path d="M0,104 L130,58 270,96 430,52 610,92 790,64 960,100 L960,104 Z" fill="#2c4a36" opacity="0.85"/>
  <rect y="98" width="960" height="10" fill="#4d7f40"/>
  <rect y="106" width="960" height="4" fill="#3a6330"/>
  <rect y="110" width="960" height="530" fill="url(#dirt)"/>
  <g fill="#1d1207" opacity="0.14">
    <rect y="240" width="960" height="10"/>
    <rect y="390" width="960" height="14"/>
    <rect y="530" width="960" height="18"/>
  </g>
  <g fill="#8a7f70" opacity="0.30">
    <ellipse cx="120" cy="310" rx="26" ry="15"/>
    <ellipse cx="540" cy="480" rx="34" ry="19"/>
    <ellipse cx="850" cy="270" rx="21" ry="12"/>
    <ellipse cx="330" cy="560" rx="28" ry="14"/>
  </g>
  <g>
    <rect y="92" width="960" height="14" rx="3" fill="#8a5f34"/>
    <rect y="92" width="960" height="5" rx="2" fill="#a57748"/>
    <rect x="234" y="80" width="15" height="28" rx="3" fill="#744e29"/>
    <rect x="634" y="80" width="15" height="28" rx="3" fill="#744e29"/>
    <rect x="434" y="80" width="15" height="28" rx="3" fill="#744e29"/>
  </g>
</svg>"##;

/// 抓钩（指向 +y = 竖直向下；灰白色，乘色染玩家色）。
const CLAW_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
  <circle cx="32" cy="13" r="8" fill="#e9e9e9"/>
  <circle cx="32" cy="13" r="8" fill="none" stroke="#9c9c9c" stroke-width="2"/>
  <circle cx="32" cy="13" r="3" fill="#8a8a8a"/>
  <path d="M26,15 C13,22 11,36 15,50 L22,50 C18,38 20,28 30,21 Z" fill="#f4f4f4"/>
  <circle cx="18" cy="53" r="4.5" fill="#d5d5d5" stroke="#9c9c9c" stroke-width="1.5"/>
  <path d="M38,15 C51,22 53,36 49,50 L42,50 C46,38 44,28 34,21 Z" fill="#f4f4f4"/>
  <circle cx="46" cy="53" r="4.5" fill="#d5d5d5" stroke="#9c9c9c" stroke-width="1.5"/>
</svg>"##;

/// 滑轮（灰白色，乘色染玩家色）。
const PULLEY_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 40 40">
  <circle cx="20" cy="20" r="15" fill="#dedede"/>
  <circle cx="20" cy="20" r="15" fill="none" stroke="#a8a8a8" stroke-width="3"/>
  <g stroke="#bdbdbd" stroke-width="3">
    <line x1="20" y1="7" x2="20" y2="33"/>
    <line x1="7" y1="20" x2="33" y2="20"/>
    <line x1="11" y1="11" x2="29" y2="29"/>
    <line x1="29" y1="11" x2="11" y2="29"/>
  </g>
  <circle cx="20" cy="20" r="5" fill="#8f8f8f"/>
  <circle cx="20" cy="20" r="2" fill="#5c5c5c"/>
</svg>"##;

/// 金块（大中小共用一张，按半径缩放）。
const GOLD_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
  <defs>
    <linearGradient id="gold" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0" stop-color="#ffe98c"/><stop offset="0.55" stop-color="#f6c645"/><stop offset="1" stop-color="#c1941f"/>
    </linearGradient>
  </defs>
  <path d="M10,34 L16,18 34,10 50,16 56,32 48,50 28,56 14,50 Z" fill="url(#gold)" stroke="#a0761c" stroke-width="2"/>
  <path d="M16,18 L34,10 50,16 38,26 22,28 Z" fill="#fff4bb" opacity="0.9"/>
  <circle cx="24" cy="38" r="4.5" fill="#fff4bb" opacity="0.55"/>
  <circle cx="42" cy="42" r="3" fill="#fff4bb" opacity="0.45"/>
  <path d="M28,56 48,50 56,32 44,38 Z" fill="#a8801f" opacity="0.5"/>
</svg>"##;

/// 钻石。
const DIAMOND_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
  <path d="M18,10 L46,10 56,26 32,58 8,26 Z" fill="#7ce4f2" stroke="#27809a" stroke-width="2"/>
  <path d="M18,10 46,10 32,26 Z" fill="#e6fcff"/>
  <path d="M8,26 32,26 32,58 Z" fill="#5ad0e2"/>
  <path d="M32,26 56,26 32,58 Z" fill="#2fa8c0"/>
  <path d="M18,10 32,26 8,26 Z" fill="#aeefFB"/>
  <path d="M46,10 56,26 32,26 Z" fill="#8fe9f5"/>
  <path d="M18,10 8,26 32,26 Z" fill="#d9fbff" opacity="0.6"/>
</svg>"##;

/// 石头。
const ROCK_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
  <path d="M8,44 14,22 34,12 54,22 56,42 44,56 20,56 Z" fill="#8d8d95" stroke="#5c5c63" stroke-width="2"/>
  <path d="M14,22 34,12 44,26 22,30 Z" fill="#a7a7af"/>
  <path d="M8,44 14,22 22,30 18,46 Z" fill="#74747c"/>
  <path d="M44,56 56,42 44,26 38,48 Z" fill="#6d6d75"/>
  <ellipse cx="26" cy="50" rx="6" ry="2.5" fill="#5aa64a" opacity="0.7"/>
</svg>"##;

/// TNT 炸药捆。
const TNT_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
  <g stroke="#7c1610" stroke-width="1.5">
    <rect x="10" y="22" width="14" height="34" rx="3" fill="#d8342a"/>
    <rect x="25" y="18" width="14" height="38" rx="3" fill="#ee4d40"/>
    <rect x="40" y="22" width="14" height="34" rx="3" fill="#d8342a"/>
  </g>
  <g fill="#f8e6c0" opacity="0.85">
    <rect x="13" y="26" width="3" height="26"/>
    <rect x="28" y="22" width="3" height="30"/>
    <rect x="43" y="26" width="3" height="26"/>
  </g>
  <rect x="16" y="32" width="32" height="10" rx="2" fill="#f2d3a0"/>
  <rect x="16" y="32" width="32" height="4" rx="1" fill="#dfba80"/>
  <path d="M32,18 C32,10 41,11 41,6" fill="none" stroke="#8a6a3a" stroke-width="2.5" stroke-linecap="round"/>
  <circle cx="41.5" cy="5" r="4" fill="#ffcf4d"/>
  <circle cx="41.5" cy="5" r="1.8" fill="#fff4bf"/>
</svg>"##;

/// 移动钱袋。
const MOVER_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
  <path d="M26,13 38,13 43,21 C54,30 54,44 46,52 C36,60 28,60 18,52 C10,44 10,30 21,21 Z"
        fill="#c98f3f" stroke="#93672a" stroke-width="2"/>
  <path d="M26,13 38,13 36,19 28,19 Z" fill="#e8b76e"/>
  <path d="M18,52 C10,44 10,30 21,21 L28,19 24,34 Z" fill="#b57c33" opacity="0.6"/>
  <circle cx="32" cy="39" r="11" fill="#ffd23e" stroke="#c9992a" stroke-width="2"/>
  <path d="M32,32 l2.3,4.6 5.1,0.7 -3.7,3.6 0.9,5.1 -4.6,-2.4 -4.6,2.4 0.9,-5.1 -3.7,-3.6 5.1,-0.7 Z" fill="#c9992a"/>
  <path d="M20,14 C22,10 26,8 32,8 C38,8 42,10 44,14" fill="none" stroke="#93672a" stroke-width="2" opacity="0"/>
</svg>"##;

// ---------- 光栅化 ----------

/// SVG → bevy `Image`（RGBA8 直 alpha：tiny-skia 是预乘，逐像素反预乘）。
fn rasterize(svg: &str, w: u32, h: u32) -> Image {
    let tree = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default())
        .expect("内置 SVG 解析失败");
    let scale = tiny_scale(&tree, w, h);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h).expect("pixmap 分配失败");
    resvg::render(&tree, scale, &mut pixmap.as_mut());
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    for px in pixmap.pixels() {
        let c = px.demultiply();
        data.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    Image::new(
        Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        data,
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::RENDER_WORLD,
    )
}

/// viewBox → 目标像素的根变换。
fn tiny_scale(tree: &resvg::usvg::Tree, w: u32, h: u32) -> resvg::tiny_skia::Transform {
    let size = tree.size();
    resvg::tiny_skia::Transform::from_scale(w as f32 / size.width(), h as f32 / size.height())
}

/// 全部游戏素材句柄。
#[derive(Resource)]
pub struct Art {
    pub background: Handle<Image>,
    pub claw: [Handle<Image>; 2],
    pub pulley: [Handle<Image>; 2],
    /// 按 `ItemKind as usize` 索引。
    pub items: [Handle<Image>; 7],
}

impl Art {
    pub fn item(&self, kind: ItemKind) -> Handle<Image> {
        self.items[kind as usize].clone()
    }
}

/// 光栅化全部素材并注册纹理。
pub fn load_art(images: &mut Assets<Image>) -> Art {
    // 背景：世界 960x640 → 2x 光栅化（Retina 清晰）。
    let background = images.add(rasterize(
        BACKGROUND_SVG,
        960 * RASTER_SCALE,
        640 * RASTER_SCALE,
    ));
    // 爪/滑轮：世界 24/30px。
    let claw_svg = images.add(rasterize(CLAW_SVG, 24 * RASTER_SCALE, 24 * RASTER_SCALE));
    let pulley_svg = images.add(rasterize(PULLEY_SVG, 30 * RASTER_SCALE, 30 * RASTER_SCALE));
    let items = [
        images.add(rasterize(GOLD_SVG, 22 * RASTER_SCALE, 22 * RASTER_SCALE)), // GoldS r11
        images.add(rasterize(GOLD_SVG, 34 * RASTER_SCALE, 34 * RASTER_SCALE)), // GoldM r17
        images.add(rasterize(GOLD_SVG, 52 * RASTER_SCALE, 52 * RASTER_SCALE)), // GoldL r26
        images.add(rasterize(DIAMOND_SVG, 18 * RASTER_SCALE, 18 * RASTER_SCALE)), // Diamond r9
        images.add(rasterize(ROCK_SVG, 44 * RASTER_SCALE, 44 * RASTER_SCALE)), // Rock r22
        images.add(rasterize(TNT_SVG, 24 * RASTER_SCALE, 24 * RASTER_SCALE)),  // Tnt r12
        images.add(rasterize(MOVER_SVG, 30 * RASTER_SCALE, 30 * RASTER_SCALE)), // Mover r15
    ];
    Art {
        background,
        claw: [claw_svg.clone(), claw_svg],
        pulley: [pulley_svg.clone(), pulley_svg],
        items,
    }
}
