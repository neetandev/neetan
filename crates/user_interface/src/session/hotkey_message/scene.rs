//! The placement of the message of a hotkey in the picture and its draw items.

use std::f32::consts::FRAC_1_SQRT_2;

use gui::{Color, Scene};
use sdl3_backend::PixelRect;

use super::VisibleMessage;
use crate::{
    gui_host::TextSource,
    session::game_scene::{EDGE_MARGIN, physical_pixels},
    texts::CatalogText,
};

/// The font size of a message in logical units. A text without enough space gets a smaller one.
const FONT_SIZE: f32 = 20.0;

/// The width of the outline of the letters at the full font size in logical units.
const OUTLINE_WIDTH: f32 = 2.0;

/// The color of the letters.
const TEXT_COLOR: Color = Color::WHITE;

/// The color of the outline of the letters.
const OUTLINE_COLOR: Color = Color::BLACK;

/// The directions of the copies of the text that form the outline.
const OUTLINE_DIRECTIONS: [(f32, f32); 8] = [
    (1.0, 0.0),
    (FRAC_1_SQRT_2, FRAC_1_SQRT_2),
    (0.0, 1.0),
    (-FRAC_1_SQRT_2, FRAC_1_SQRT_2),
    (-1.0, 0.0),
    (-FRAC_1_SQRT_2, -FRAC_1_SQRT_2),
    (0.0, -1.0),
    (FRAC_1_SQRT_2, -FRAC_1_SQRT_2),
];

impl VisibleMessage {
    /// Draws the message in one line into the bottom left corner of `area` in `scene`, which
    /// takes physical pixels. `scale` is the count of physical pixels per logical unit. The text
    /// keeps the margin to every edge of `area` and shrinks until it fits. `text` is the buffer
    /// of the text.
    ///
    /// The outline copies overlap below the letters and add up their opacity. A fading outline
    /// loses its opacity faster than the letters and keeps them bright.
    pub(in crate::session) fn draw(
        self,
        scene: &mut Scene,
        text: &mut String,
        source: &mut TextSource<'_>,
        area: PixelRect,
        scale: f32,
    ) {
        text.clear();
        let _ = self.message.write_text(source.catalog, text);
        let run = source.fonts.shape(source.font, text);
        let metrics = source.fonts.metrics(source.font);

        let margin = physical_pixels(EDGE_MARGIN, scale) as f32;
        let full_size = FONT_SIZE * scale;
        let full_outline = physical_pixels(OUTLINE_WIDTH, scale) as f32;
        let free_width = (area.width as f32 - 2.0 * (margin + full_outline)).max(0.0);
        let size = full_size.min(free_width / run.advance);
        let size = if metrics.cap_height > 0.0 {
            (metrics.cap_height * size).floor() / metrics.cap_height
        } else {
            size
        };
        let outline = (full_outline * size / full_size).round().max(1.0);
        let left = area.x as f32 + margin + outline;
        let bottom = (area.y + area.height) as f32 - margin - outline;
        let baseline = (bottom + metrics.descent * size).floor();

        let outline_color = OUTLINE_COLOR.with_alpha(self.intensity.powi(3));
        for (x, y) in OUTLINE_DIRECTIONS {
            let origin = (left + x * outline, baseline + y * outline);
            scene.run(origin, size, &run, outline_color);
        }
        let text_color = TEXT_COLOR.with_alpha(1.0 - (1.0 - self.intensity).powi(2));
        scene.run((left, baseline), size, &run, text_color);
    }
}

#[cfg(test)]
mod tests {
    use gui::{FontId, Fonts, Instance};
    use i18n::Catalog;
    use sdl3_backend::fitted_destination;

    use super::*;
    use crate::{
        gui_test_support::repository_font,
        session::{
            access_lights::AccessLights,
            game_scene::GameScene,
            hotkey_message::{ALL_MESSAGES, HotkeyMessage},
        },
        texts::{english, in_catalog, repository::repository_catalogs},
    };

    /// The aspect ratio of the picture in the tests.
    const ASPECT_RATIO: f64 = 4.0 / 3.0;

    /// The smallest readable font size in logical units.
    const READABLE_SIZE: f32 = 11.0;

    /// The font of the repository.
    fn repository_fonts() -> (Fonts, FontId) {
        let mut fonts = Fonts::new();
        let font = fonts
            .add(repository_font())
            .expect("the repository font parses");
        (fonts, font)
    }

    /// The draw items of `message` in `catalog` and of `lights` in an output of `output_size`
    /// pixels with a 4:3 picture at `scale`: the glyphs of the message and the other items.
    fn draw_items(
        (fonts, font): (&mut Fonts, FontId),
        catalog: &Catalog,
        message: VisibleMessage,
        lights: AccessLights,
        output_size: (u32, u32),
        scale: f32,
    ) -> (Vec<Instance>, Vec<Instance>) {
        let mut game_scene = GameScene::new();
        let source = TextSource {
            fonts,
            font,
            catalog,
        };
        let overlay = game_scene
            .draw(
                lights,
                Some(message),
                output_size,
                ASPECT_RATIO,
                scale,
                Some(source),
            )
            .expect("the message is visible");
        let mut glyphs = overlay.scene.instances().to_vec();
        let end = glyphs
            .iter()
            .position(|instance| instance.kind[0] != Instance::KIND_GLYPH)
            .unwrap_or(glyphs.len());
        let others = glyphs.split_off(end);
        (glyphs, others)
    }

    /// The edges `[left, top, right, bottom]` around the glyphs `glyphs`.
    fn edges(glyphs: &[Instance]) -> [f32; 4] {
        glyphs.iter().fold(
            [f32::MAX, f32::MAX, f32::MIN, f32::MIN],
            |[left, top, right, bottom], instance| {
                let [x, y, width, height] = instance.rect;
                [
                    left.min(x),
                    top.min(y),
                    right.max(x + width),
                    bottom.max(y + height),
                ]
            },
        )
    }

    /// Verifies that every message in every language keeps the margin to the edges of the
    /// picture and to the lights over it, starts at the left margin and stays readable. A message
    /// that fits at the full font size takes it, apart from the rounding of the cap height.
    #[test]
    fn every_message_fits_into_the_bottom_left_corner_of_the_picture() {
        let (mut fonts, font) = repository_fonts();
        let em_cap_height = fonts.metrics(font).cap_height;
        for (output_size, scale) in [(960, 600), (1280, 960), (1920, 1080)]
            .into_iter()
            .flat_map(|output_size| [(output_size, 1.0), (output_size, 2.0)])
        {
            let picture = fitted_destination(output_size.0, output_size.1, ASPECT_RATIO);
            let picture_right = (picture.x + picture.width) as f32;
            let picture_bottom = (picture.y + picture.height) as f32;
            let margin = EDGE_MARGIN * scale;
            for catalog in repository_catalogs() {
                for message in ALL_MESSAGES {
                    let (glyphs, lights) = draw_items(
                        (&mut fonts, font),
                        catalog,
                        VisibleMessage {
                            message,
                            intensity: 1.0,
                        },
                        AccessLights::ALL_LARGE,
                        output_size,
                        scale,
                    );
                    let case = format!("{message:?} {} {output_size:?} {scale}", catalog.tag());
                    let [left, _, right, bottom] = edges(&glyphs);
                    let left_limit = picture.x as f32 + margin;
                    assert!(left >= left_limit, "{case}: {left}");
                    assert!(left <= left_limit + 4.0 * scale, "{case}: {left}");
                    let right_limit = picture_right.min(lights[0].rect[0]) - margin;
                    assert!(right <= right_limit, "{case}: {right}");
                    assert!(bottom <= picture_bottom - margin, "{case}: {bottom}");
                    assert!(
                        bottom >= picture_bottom - margin - 10.0 * scale,
                        "{case}: {bottom}"
                    );
                    let size = 1.0 / glyphs[0].parameters[2].abs();
                    assert!(size >= READABLE_SIZE * scale, "{case}: {size}");
                    let full_size = FONT_SIZE * scale;
                    let text = in_catalog(catalog, &message).to_string();
                    let full_width = fonts.measure(font, full_size, &text);
                    if left_limit + full_width + 2.0 * OUTLINE_WIDTH * scale <= right_limit {
                        let smallest = full_size - 1.0 / em_cap_height;
                        assert!(size > smallest, "{case}: {size}");
                    }
                }
            }
        }
    }

    #[test]
    fn black_copies_surround_the_white_letters_on_every_side() {
        let (mut fonts, font) = repository_fonts();
        let (glyphs, _) = draw_items(
            (&mut fonts, font),
            english(),
            VisibleMessage::SCALING,
            AccessLights::default(),
            (1280, 960),
            1.0,
        );
        let letters = glyphs.len() / (OUTLINE_DIRECTIONS.len() + 1);
        let (outline, text) = glyphs.split_at(glyphs.len() - letters);
        assert!(
            outline
                .iter()
                .all(|glyph| glyph.color == [0.0, 0.0, 0.0, 1.0])
        );
        assert!(text.iter().all(|glyph| glyph.color == [1.0; 4]));
        let [left, top, right, bottom] = edges(text);
        let outer = edges(outline);
        let expected = [left - 2.0, top - 2.0, right + 2.0, bottom + 2.0];
        for (edge, expected) in outer.into_iter().zip(expected) {
            assert!((edge - expected).abs() < 1e-3, "{outer:?} {expected:?}");
        }
    }

    #[test]
    fn the_outline_fades_faster_than_the_letters() {
        let (mut fonts, font) = repository_fonts();
        let mut opacities = |intensity: f32| {
            let (glyphs, _) = draw_items(
                (&mut fonts, font),
                english(),
                VisibleMessage {
                    message: HotkeyMessage::CrtEffect(true),
                    intensity,
                },
                AccessLights::default(),
                (1280, 960),
                1.0,
            );
            (glyphs[0].color[3], glyphs[glyphs.len() - 1].color[3])
        };
        assert_eq!(opacities(1.0), (1.0, 1.0));
        let (outline, letters) = opacities(0.5);
        assert!(outline < 0.5 && letters > 0.5, "{outline} {letters}");
        let (outline, letters) = opacities(0.05);
        assert!(outline < 0.1 && letters < 0.1, "{outline} {letters}");
    }
}
