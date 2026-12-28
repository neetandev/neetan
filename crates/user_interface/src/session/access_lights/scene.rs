//! The placement of the access lights in the window and their draw items.

use gui::{Color, FontId, Fonts, Rect, RectStyle, Scene};
use sdl3_backend::PixelRect;

use super::{AccessLights, LIGHT_COUNT, LightSize};
use crate::session::game_scene::{EDGE_MARGIN, physical_pixels};

/// The colors of the lights in slot order: floppy disk, hard disk, CD-ROM.
const LIGHT_COLORS: [Color; LIGHT_COUNT] = [
    Color::hex(0xFF2828),
    Color::hex(0xFFC800),
    Color::hex(0x28DC3C),
];

/// The labels of the lights in slot order. They are equal in every language.
const LIGHT_LABELS: [&str; LIGHT_COUNT] = ["FDD", "HDD", "CD"];

/// The color of the labels.
const LABEL_COLOR: Color = Color::BLACK;

/// The color of the outline of a light over the picture.
const OUTLINE_COLOR: Color = Color::BLACK;

/// The opacity of the outline of a fully lit light.
const OUTLINE_OPACITY: f32 = 0.75;

/// The measures of a light size in logical units.
struct LightDesign {
    /// The height of a light.
    height: f32,
    /// The width of a light.
    width: f32,
    /// The gap between two lights.
    gap: f32,
    /// The corner radius of a light.
    radius: f32,
    /// The font size of the labels. `None` draws no labels.
    label_size: Option<f32>,
}

/// The design of the small lights.
const SMALL_DESIGN: LightDesign = LightDesign {
    height: 8.0,
    width: 16.0,
    gap: 4.0,
    radius: 0.0,
    label_size: None,
};

/// The design of the large lights.
const LARGE_DESIGN: LightDesign = LightDesign {
    height: 20.0,
    width: 44.0,
    gap: 6.0,
    radius: 3.0,
    label_size: Some(14.0),
};

impl LightSize {
    /// The design of the lights of this size.
    fn design(self) -> &'static LightDesign {
        match self {
            Self::Small => &SMALL_DESIGN,
            Self::Large => &LARGE_DESIGN,
        }
    }
}

/// The width of the outline of a light over the picture in logical units.
const OUTLINE_WIDTH: f32 = 1.5;

/// The rectangles of the light slots and the measures of the lights in output pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LightLayout {
    /// The colored rectangle of each slot, from left to right in slot order.
    slots: [PixelRect; LIGHT_COUNT],
    /// The width of the dark outline around each slot. Zero in the black border.
    outline_width: u32,
    /// The corner radius of the colored rectangles.
    radius: f32,
    /// The font size of the labels. `None` draws no labels.
    label_size: Option<f32>,
}

impl LightLayout {
    /// Places the lights of `design` in the bottom right corner of an output of `output_size`
    /// pixels that shows the picture at `picture`. The sizes are logical units times `scale`
    /// physical pixels.
    ///
    /// The lights sit in the black border when the right or the bottom border holds them with a
    /// margin on both sides. Otherwise they sit over the picture with a dark outline around
    /// them, inset from its bottom right corner by the margin plus the outline.
    fn new(design: &LightDesign, output_size: (u32, u32), picture: PixelRect, scale: f32) -> Self {
        let height = physical_pixels(design.height, scale);
        let width = physical_pixels(design.width, scale);
        let gap = physical_pixels(design.gap, scale);
        let margin = physical_pixels(EDGE_MARGIN, scale);
        let group_width = width * LIGHT_COUNT as u32 + gap * (LIGHT_COUNT as u32 - 1);

        let (output_width, output_height) = output_size;
        let picture_right = picture.x + picture.width;
        let picture_bottom = picture.y + picture.height;
        let right_border = output_width.saturating_sub(picture_right);
        let bottom_border = output_height.saturating_sub(picture_bottom);
        let in_border =
            right_border >= group_width + 2 * margin || bottom_border >= height + 2 * margin;

        let (anchor_right, anchor_bottom, outline_width) = if in_border {
            (output_width, output_height, 0)
        } else {
            (
                picture_right,
                picture_bottom,
                physical_pixels(OUTLINE_WIDTH, scale),
            )
        };
        let inset = margin + outline_width;
        let left = anchor_right.saturating_sub(inset + group_width);
        let top = anchor_bottom.saturating_sub(inset + height);
        let slots = std::array::from_fn(|slot| PixelRect {
            x: left + slot as u32 * (width + gap),
            y: top,
            width,
            height,
        });
        Self {
            slots,
            outline_width,
            radius: design.radius * scale,
            label_size: design.label_size.map(|size| size * scale),
        }
    }

    /// The left edge of the lights with their outline when they sit over the picture. Lights in
    /// the black border give `None`.
    pub(crate) fn left_over_picture(&self) -> Option<u32> {
        (self.outline_width > 0).then(|| self.slots[0].x.saturating_sub(self.outline_width))
    }
}

impl AccessLights {
    /// The placement of the lights in an output of `output_size` pixels that shows the picture
    /// at `picture`. `display_scale` is the count of physical pixels per logical unit. The
    /// placement is independent of the intensities.
    pub(crate) fn layout(
        self,
        output_size: (u32, u32),
        picture: PixelRect,
        display_scale: f32,
    ) -> LightLayout {
        LightLayout::new(self.size.design(), output_size, picture, display_scale)
    }

    /// Draws the lit lights at `layout` into `scene`, which takes physical pixels. The labels
    /// take their glyphs from the font family of `fonts`. Without fonts the lights have no
    /// labels.
    pub(crate) fn draw(
        self,
        scene: &mut Scene,
        layout: &LightLayout,
        fonts: Option<(&mut Fonts, FontId)>,
    ) {
        let mut labels = layout.label_size.zip(fonts);
        for (index, intensity) in self.intensities().into_iter().enumerate() {
            if intensity <= 0.0 {
                continue;
            }
            draw_light(scene, layout, index, intensity);
            if let Some((size, (fonts, font))) = &mut labels {
                draw_label(
                    scene,
                    fonts,
                    *font,
                    *size,
                    layout.slots[index],
                    LIGHT_LABELS[index],
                    intensity,
                );
            }
        }
    }
}

/// Draws the light in the slot `index` of `layout` with its outline. `intensity` scales the
/// opacity of the light and of its outline.
fn draw_light(scene: &mut Scene, layout: &LightLayout, index: usize, intensity: f32) {
    let slot = layout.slots[index];
    let outline = layout.outline_width as f32;
    let radius = if layout.radius > 0.0 {
        layout.radius + outline
    } else {
        0.0
    };
    let outlined = Rect::new(
        slot.x as f32 - outline,
        slot.y as f32 - outline,
        slot.width as f32 + 2.0 * outline,
        slot.height as f32 + 2.0 * outline,
    );
    let style = RectStyle::filled(LIGHT_COLORS[index].with_alpha(intensity), radius).with_stroke(
        outline,
        OUTLINE_COLOR.with_alpha(OUTLINE_OPACITY * intensity),
    );
    scene.rect(outlined, &style);
}

/// Draws `label` in the font family `font` at `size` pixels per em into the center of `slot`.
/// The capital letters define the vertical center, and their height rounds to whole pixels.
/// The opacity rises faster than `intensity` and keeps the label readable on a fading light.
fn draw_label(
    scene: &mut Scene,
    fonts: &mut Fonts,
    font: FontId,
    size: f32,
    slot: PixelRect,
    label: &str,
    intensity: f32,
) {
    let run = fonts.shape(font, label);
    let em_cap_height = fonts.metrics(font).cap_height;
    let cap_height = (em_cap_height * size).round().max(1.0);
    let size = if em_cap_height > 0.0 {
        cap_height / em_cap_height
    } else {
        size
    };
    let left = slot.x as f32 + (slot.width as f32 - run.advance * size) / 2.0;
    let baseline = slot.y as f32 + (slot.height as f32 + cap_height) / 2.0;
    scene.run(
        (left, baseline),
        size,
        &run,
        LABEL_COLOR.with_alpha(1.0 - (1.0 - intensity).powi(2)),
    );
}

#[cfg(test)]
mod tests {
    use gui::{Instance, Rasterizer, SlugData};
    use sdl3_backend::fitted_destination;

    use super::*;
    use crate::gui_test_support::repository_font;

    /// The aspect ratio of the picture in the tests.
    const ASPECT_RATIO: f64 = 4.0 / 3.0;

    /// The layout of the lights of `design` at `scale` of an output of `output_size` pixels
    /// with a 4:3 picture.
    fn design_layout(design: &LightDesign, output_size: (u32, u32), scale: f32) -> LightLayout {
        let picture = fitted_destination(output_size.0, output_size.1, ASPECT_RATIO);
        LightLayout::new(design, output_size, picture, scale)
    }

    /// The layout of the small lights at `scale` of an output of `output_size` pixels with a
    /// 4:3 picture.
    fn layout(output_size: (u32, u32), scale: f32) -> LightLayout {
        design_layout(&SMALL_DESIGN, output_size, scale)
    }

    /// The layout of the large lights at `scale` of an output of `output_size` pixels with a
    /// 4:3 picture.
    fn large_layout(output_size: (u32, u32), scale: f32) -> LightLayout {
        design_layout(&LARGE_DESIGN, output_size, scale)
    }

    /// The font of the repository.
    fn repository_fonts() -> (Fonts, FontId) {
        let mut fonts = Fonts::new();
        let font = fonts
            .add(repository_font())
            .expect("the repository font parses");
        (fonts, font)
    }

    /// Asserts the light size `width` x `height` and the spacing `gap` of the slots in a row
    /// whose last slot ends `margin` pixels before `right` and `bottom`.
    fn assert_row(
        layout: &LightLayout,
        (width, height, gap): (u32, u32, u32),
        (right, bottom, margin): (u32, u32, u32),
    ) {
        for slot in layout.slots {
            assert_eq!((slot.width, slot.height), (width, height));
            assert_eq!(slot.y + slot.height, bottom - margin);
        }
        let [first, second, third] = layout.slots;
        assert_eq!(second.x, first.x + width + gap);
        assert_eq!(third.x, second.x + width + gap);
        assert_eq!(third.x + third.width, right - margin);
    }

    /// The scene of `lights` in an output of `output_size` pixels with a 4:3 picture at `scale`.
    fn scene_of(
        lights: AccessLights,
        output_size: (u32, u32),
        scale: f32,
        fonts: Option<(&mut Fonts, FontId)>,
    ) -> Scene {
        let picture = fitted_destination(output_size.0, output_size.1, ASPECT_RATIO);
        let layout = lights.layout(output_size, picture, scale);
        let mut scene = Scene::new();
        scene.begin(1.0, Color::TRANSPARENT);
        lights.draw(&mut scene, &layout, fonts);
        scene.finish();
        scene
    }

    /// The RGBA8 pixels of `lights` without a font in an output of `width` x `height` pixels at
    /// `scale`.
    fn render(lights: AccessLights, (width, height): (u32, u32), scale: f32) -> Vec<[u8; 4]> {
        let scene = scene_of(lights, (width, height), scale, None);
        let mut output = vec![0; width as usize * height as usize * 4];
        Rasterizer::with_thread_count(1).rasterize(
            &scene,
            &SlugData::default(),
            width,
            height,
            &mut output,
        );
        output.as_chunks::<4>().0.to_vec()
    }

    #[test]
    fn a_pillarbox_border_holds_the_lights_at_the_window_corner() {
        let layout_1x = layout((1920, 1080), 1.0);
        assert_eq!(layout_1x.outline_width, 0);
        assert_row(&layout_1x, (16, 8, 4), (1920, 1080, 8));

        let layout_2x = layout((1920, 1080), 2.0);
        assert_eq!(layout_2x.outline_width, 0);
        assert_row(&layout_2x, (32, 16, 8), (1920, 1080, 16));
        assert!(layout_2x.slots[0].x >= 240 + 1440 + 16);
    }

    #[test]
    fn a_letterbox_border_holds_the_lights_at_the_window_corner() {
        let layout_1x = layout((1280, 1024), 1.0);
        assert_eq!(layout_1x.outline_width, 0);
        assert_row(&layout_1x, (16, 8, 4), (1280, 1024, 8));
        assert!(layout_1x.slots[0].y >= 32 + 960 + 8);

        let layout_2x = layout((1280, 1104), 2.0);
        assert_eq!(layout_2x.outline_width, 0);
        assert_row(&layout_2x, (32, 16, 8), (1280, 1104, 16));
        assert!(layout_2x.slots[0].y >= 72 + 960 + 16);
    }

    #[test]
    fn a_thin_border_puts_the_lights_over_the_picture_with_an_outline() {
        let layout_1x = layout((1000, 760), 1.0);
        assert_eq!(layout_1x.outline_width, 2);
        assert_row(&layout_1x, (16, 8, 4), (1000, 5 + 750, 8 + 2));

        let layout_2x = layout((1280, 1024), 2.0);
        assert_eq!(layout_2x.outline_width, 3);
        assert_row(&layout_2x, (32, 16, 8), (1280, 32 + 960, 16 + 3));
    }

    #[test]
    fn an_exact_fit_puts_the_lights_over_the_picture_at_the_window_corner() {
        let layout_1x = layout((1600, 1200), 1.0);
        assert_eq!(layout_1x.outline_width, 2);
        assert_row(&layout_1x, (16, 8, 4), (1600, 1200, 8 + 2));

        let layout_2x = layout((1600, 1200), 2.0);
        assert_eq!(layout_2x.outline_width, 3);
        assert_row(&layout_2x, (32, 16, 8), (1600, 1200, 16 + 3));
    }

    #[test]
    fn a_fractional_scale_rounds_every_size_to_whole_pixels() {
        assert_row(&layout((1920, 1080), 1.25), (20, 10, 5), (1920, 1080, 10));
        assert_row(&layout((1920, 1080), 1.1), (18, 9, 4), (1920, 1080, 9));
        let over_picture = layout((1600, 1200), 1.5);
        assert_eq!(over_picture.outline_width, 2);
        assert_row(&over_picture, (24, 12, 6), (1600, 1200, 12 + 2));
    }

    #[test]
    fn the_size_of_the_lights_is_independent_of_the_window_size() {
        for output_size in [(1280, 960), (1600, 1200), (3840, 2160)] {
            let slot = layout(output_size, 1.5).slots[0];
            assert_eq!((slot.width, slot.height), (24, 12));
        }
    }

    #[test]
    fn only_lights_over_the_picture_have_a_left_edge_in_the_picture() {
        assert_eq!(layout((1920, 1080), 1.0).left_over_picture(), None);
        assert_eq!(layout((1280, 1024), 1.0).left_over_picture(), None);
        assert_eq!(
            layout((1600, 1200), 1.0).left_over_picture(),
            Some(1600 - 10 - 56 - 2)
        );
    }

    #[test]
    fn a_lit_light_keeps_its_slot_and_its_color_when_the_others_are_dark() {
        let size = (1920, 1080);
        let slots = layout(size, 1.25).slots;
        let colors = [[255, 40, 40, 255], [255, 200, 0, 255], [40, 220, 60, 255]];
        let single_lights = [
            AccessLights {
                floppy: 1.0,
                ..AccessLights::default()
            },
            AccessLights {
                hard_disk: 1.0,
                ..AccessLights::default()
            },
            AccessLights {
                cdrom: 1.0,
                ..AccessLights::default()
            },
        ];
        for ((lights, slot), color) in single_lights.into_iter().zip(slots).zip(colors) {
            let pixels = render(lights, size, 1.25);
            for (index, pixel) in pixels.iter().enumerate() {
                let x = index as u32 % size.0;
                let y = index as u32 / size.0;
                let inside = (slot.x..slot.x + slot.width).contains(&x)
                    && (slot.y..slot.y + slot.height).contains(&y);
                let expected = if inside { color } else { [0; 4] };
                assert_eq!(*pixel, expected, "at {x}, {y}");
            }
        }
    }

    #[test]
    fn a_light_over_the_picture_has_an_outline_and_both_fade() {
        let size = (1280, 960);
        let lights = AccessLights {
            cdrom: 0.5,
            ..AccessLights::default()
        };
        let layout = layout(size, 1.5);
        let slot = layout.slots[2];
        assert_eq!(layout.outline_width, 2);
        let pixels = render(lights, size, 1.5);
        let pixel = |x: u32, y: u32| pixels[(y * size.0 + x) as usize];
        let light = [20, 110, 30, 128];
        let outline = [0, 0, 0, 96];
        let (right, bottom) = (slot.x + slot.width, slot.y + slot.height);
        assert_eq!(pixel(slot.x, slot.y), light);
        assert_eq!(pixel(right - 1, bottom - 1), light);
        for distance in [1, 2] {
            assert_eq!(pixel(slot.x - distance, slot.y - distance), outline);
            assert_eq!(pixel(right - 1 + distance, bottom - 1 + distance), outline);
        }
        assert_eq!(pixel(slot.x - 3, slot.y), [0; 4]);
        assert_eq!(pixel(right - 1, bottom + 2), [0; 4]);
    }

    #[test]
    fn a_border_holds_the_large_lights_at_the_window_corner() {
        for (output_size, scale, light, margin) in [
            ((1920, 1080), 1.0, (44, 20, 6), 8),
            ((1920, 1080), 1.25, (55, 25, 8), 10),
            ((3840, 2160), 2.0, (88, 40, 12), 16),
            ((1280, 1040), 1.0, (44, 20, 6), 8),
        ] {
            let layout = large_layout(output_size, scale);
            assert_eq!(layout.outline_width, 0, "{output_size:?}");
            assert_row(&layout, light, (output_size.0, output_size.1, margin));
        }
    }

    #[test]
    fn a_thin_border_puts_the_large_lights_over_the_picture_with_an_outline() {
        for (scale, light, margin, outline_width) in [
            (1.0, (44, 20, 6), 8, 2),
            (1.25, (55, 25, 8), 10, 2),
            (2.0, (88, 40, 12), 16, 3),
        ] {
            let layout = large_layout((1000, 760), scale);
            assert_eq!(layout.outline_width, outline_width);
            assert_row(&layout, light, (1000, 5 + 750, margin + outline_width));
        }
    }

    #[test]
    fn the_size_of_the_large_lights_is_independent_of_the_window_size() {
        for output_size in [(640, 480), (1280, 960), (1600, 1200), (3840, 2160)] {
            let layout = large_layout(output_size, 1.5);
            let slot = layout.slots[0];
            assert_eq!((slot.width, slot.height), (66, 30));
            assert_eq!(layout.label_size, Some(21.0));
        }
    }

    #[test]
    fn each_label_lies_in_the_center_of_its_light() {
        let (mut fonts, font) = repository_fonts();
        for output_size in [(1920, 1080), (1280, 960)] {
            for scale in [1.0, 1.25, 1.5, 2.0] {
                let slots = large_layout(output_size, scale).slots;
                let scene = scene_of(
                    AccessLights::ALL_LARGE,
                    output_size,
                    scale,
                    Some((&mut fonts, font)),
                );
                let glyphs: Vec<[f32; 4]> = scene
                    .instances()
                    .iter()
                    .filter(|instance| instance.kind[0] == Instance::KIND_GLYPH)
                    .map(|instance| instance.rect)
                    .collect();
                let mut glyphs = glyphs.as_slice();
                for (slot, label) in slots.into_iter().zip(LIGHT_LABELS) {
                    let (letters, rest) = glyphs.split_at(label.len());
                    glyphs = rest;
                    let left = letters[0][0];
                    let [last_left, _, last_width, _] = letters[letters.len() - 1];
                    let left_space = left - slot.x as f32;
                    let right_space = (slot.x + slot.width) as f32 - (last_left + last_width);
                    assert!(left_space >= 4.0 * scale, "{label} at {scale}");
                    assert!(
                        (left_space - right_space).abs() <= scale,
                        "{label} at {scale}"
                    );
                    for [_, top, _, height] in letters {
                        let top_space = top - slot.y as f32;
                        let bottom_space = (slot.y + slot.height) as f32 - (top + height);
                        assert!(top_space >= 4.0 * scale, "{label} at {scale}");
                        assert!(
                            (top_space - bottom_space).abs() <= 1.5,
                            "{label} at {scale}: {top_space} {bottom_space}"
                        );
                    }
                }
                assert!(glyphs.is_empty());
            }
        }
    }

    #[test]
    fn a_label_is_dark_and_fades_with_its_light() {
        let (mut fonts, font) = repository_fonts();
        let mut opacity = |intensity: f32| {
            let lights = AccessLights {
                hard_disk: intensity,
                size: LightSize::Large,
                ..AccessLights::default()
            };
            let scene = scene_of(lights, (1920, 1080), 1.0, Some((&mut fonts, font)));
            let instances = scene.instances();
            assert_eq!(instances.len(), 1 + LIGHT_LABELS[1].len());
            let [red, green, blue, alpha] = instances[1].color;
            assert_eq!([red, green, blue], [0.0; 3]);
            alpha
        };
        assert_eq!(opacity(1.0), 1.0);
        let half = opacity(0.5);
        assert!(half > 0.5 && half < 1.0, "{half}");
        assert!(opacity(0.1) < 0.25);
    }

    #[test]
    fn the_large_lights_draw_without_a_font() {
        let size = (1920, 1080);
        let slots = large_layout(size, 1.0).slots;
        let pixels = render(AccessLights::ALL_LARGE, size, 1.0);
        let colors = [[255, 40, 40, 255], [255, 200, 0, 255], [40, 220, 60, 255]];
        for (slot, color) in slots.into_iter().zip(colors) {
            for y in slot.y + 4..slot.y + slot.height - 4 {
                for x in slot.x..slot.x + slot.width {
                    assert_eq!(pixels[(y * size.0 + x) as usize], color, "at {x}, {y}");
                }
            }
        }
    }
}
