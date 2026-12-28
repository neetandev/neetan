//! The scene of the elements over the running game and the measures that the elements share.

use std::time::Duration;

use gui::{Color, Scene, SlugData};
use sdl3_backend::{Overlay, PixelRect, fitted_destination};

use super::{access_lights::AccessLights, hotkey_message::VisibleMessage};
use crate::gui_host::TextSource;

/// The distance of the elements from the edge of the window or of the picture in logical units.
pub(super) const EDGE_MARGIN: f32 = 8.0;

/// Returns `logical` logical units in whole physical pixels at `scale`, at least one pixel.
pub(super) fn physical_pixels(logical: f32, scale: f32) -> u32 {
    (logical * scale).round().max(1.0) as u32
}

/// The intensity of an element `elapsed` after its start: 1 during the time `hold`, a linear
/// fade to 0 over the time `fade`, then 0.
pub(super) fn fading_intensity(elapsed: Duration, hold: Duration, fade: Duration) -> f32 {
    let fading = elapsed.saturating_sub(hold).as_secs_f32() / fade.as_secs_f32();
    (1.0 - fading).max(0.0)
}

/// Returns `display_scale`, or 1 for a display scale that is not positive or not finite.
fn valid_scale(display_scale: f32) -> f32 {
    if display_scale.is_finite() && display_scale > 0.0 {
        display_scale
    } else {
        1.0
    }
}

/// The scene of the elements over the running game. It keeps its memory between frames.
///
/// The elements round their sizes to whole physical pixels. The scene takes these pixels at
/// scale 1.
pub(crate) struct GameScene {
    /// The draw items of the visible elements.
    scene: Scene,
    /// The empty glyph and path data of a scene without fonts.
    slug: SlugData,
    /// The text of the message in the language of the last draw.
    message_text: String,
}

impl GameScene {
    /// An empty scene.
    pub(crate) fn new() -> Self {
        Self {
            scene: Scene::new(),
            slug: SlugData::default(),
            message_text: String::new(),
        }
    }

    /// Draws `lights` and `message` for an output of `output_size` pixels that shows a picture
    /// with `aspect_ratio`. `display_scale` is the count of physical pixels per logical unit. A
    /// scale that is not positive counts as 1. The text takes its glyphs and its language from
    /// `text_source`. Without it the scene has no text. Returns `None` when no element is
    /// visible.
    ///
    /// The message lies in the bottom left corner of the picture. It ends before lights over the
    /// picture, whether they are lit or dark.
    ///
    /// The overlay refers to the glyph data of `text_source` with and without text. The
    /// reference stays the same between frames and causes no repeated upload.
    pub(crate) fn draw<'a>(
        &'a mut self,
        lights: AccessLights,
        message: Option<VisibleMessage>,
        output_size: (u32, u32),
        aspect_ratio: f64,
        display_scale: f32,
        mut text_source: Option<TextSource<'a>>,
    ) -> Option<Overlay<'a>> {
        let message = message.zip(text_source.as_mut());
        if lights.is_dark() && message.is_none() {
            return None;
        }
        let scale = valid_scale(display_scale);
        let (output_width, output_height) = output_size;
        let picture = fitted_destination(output_width, output_height, aspect_ratio);
        let light_layout = lights.layout(output_size, picture, scale);

        self.scene.begin(1.0, Color::TRANSPARENT);
        if let Some((message, text_source)) = message {
            let width = light_layout
                .left_over_picture()
                .map_or(picture.width, |left| left.saturating_sub(picture.x));
            let area = PixelRect { width, ..picture };
            message.draw(
                &mut self.scene,
                &mut self.message_text,
                text_source,
                area,
                scale,
            );
        }
        let light_fonts = text_source
            .as_mut()
            .map(|source| (&mut *source.fonts, source.font));
        lights.draw(&mut self.scene, &light_layout, light_fonts);
        self.scene.finish();

        Some(Overlay {
            scene: &self.scene,
            slug: text_source.map_or(&self.slug, |source| source.fonts.slug()),
        })
    }
}

#[cfg(test)]
mod tests {
    use gui::{FontId, Fonts, Rasterizer};
    use test_support::allocation::count_allocations;

    use super::*;
    use crate::{gui_test_support::repository_font, texts::english};

    /// The aspect ratio of the picture in the tests.
    const ASPECT_RATIO: f64 = 4.0 / 3.0;

    /// The number of access lights.
    const LIGHT_COUNT: usize = 3;

    /// The number of letters in the labels `FDD`, `HDD` and `CD`.
    const LABEL_LETTERS: usize = 8;

    /// The font of the repository.
    fn repository_fonts() -> (Fonts, FontId) {
        let mut fonts = Fonts::new();
        let font = fonts
            .add(repository_font())
            .expect("the repository font parses");
        (fonts, font)
    }

    /// The English texts in the font family `font` of `fonts`.
    fn english_source(fonts: &mut Fonts, font: FontId) -> TextSource<'_> {
        TextSource {
            fonts,
            font,
            catalog: english(),
        }
    }

    #[test]
    fn an_invalid_scale_counts_as_one() {
        for scale in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(valid_scale(scale), 1.0);
        }
        assert_eq!(valid_scale(1.25), 1.25);
    }

    #[test]
    fn dark_lights_without_a_message_draw_no_overlay() {
        let (mut fonts, font) = repository_fonts();
        let mut game_scene = GameScene::new();
        let overlay = game_scene.draw(
            AccessLights::default(),
            None,
            (1920, 1080),
            ASPECT_RATIO,
            1.0,
            Some(english_source(&mut fonts, font)),
        );
        assert!(overlay.is_none());
    }

    #[test]
    fn a_message_draws_with_dark_lights() {
        let (mut fonts, font) = repository_fonts();
        let mut game_scene = GameScene::new();
        let overlay = game_scene
            .draw(
                AccessLights::default(),
                Some(VisibleMessage::SCALING),
                (1280, 960),
                ASPECT_RATIO,
                1.0,
                Some(english_source(&mut fonts, font)),
            )
            .expect("the message is visible");
        assert!(!overlay.scene.is_empty());
    }

    #[test]
    fn a_message_without_fonts_draws_nothing() {
        let mut game_scene = GameScene::new();
        let mut items = |lights| {
            game_scene
                .draw(
                    lights,
                    Some(VisibleMessage::SCALING),
                    (1280, 960),
                    ASPECT_RATIO,
                    1.0,
                    None,
                )
                .map(|overlay| overlay.scene.len())
        };
        assert_eq!(items(AccessLights::default()), None);
        assert_eq!(items(AccessLights::ALL_LARGE), Some(LIGHT_COUNT));
    }

    /// Verifies that the last light ends at the margin from the corner of the window in a wide
    /// border, and at the margin and the outline from the corner of the picture in a thin one.
    #[test]
    fn the_lights_follow_the_fitted_picture() {
        for ((width, height), (right, bottom)) in [
            ((1920, 1080), (1920 - 8, 1080 - 8)),
            ((1000, 760), (1000 - 10, 755 - 10)),
        ] {
            let mut game_scene = GameScene::new();
            let overlay = game_scene
                .draw(
                    AccessLights::ALL_SMALL,
                    None,
                    (width, height),
                    ASPECT_RATIO,
                    1.0,
                    None,
                )
                .expect("the lights are lit");
            let mut output = vec![0; width as usize * height as usize * 4];
            Rasterizer::with_thread_count(1).rasterize(
                overlay.scene,
                overlay.slug,
                width,
                height,
                &mut output,
            );
            let pixels = output.as_chunks::<4>().0;
            let pixel = |x: u32, y: u32| pixels[(y * width + x) as usize];
            let light = [40, 220, 60, 255];
            assert_eq!(pixel(right - 1, bottom - 1), light);
            assert_ne!(pixel(right, bottom - 1), light);
            assert_ne!(pixel(right - 1, bottom), light);
        }
    }

    #[test]
    fn the_overlay_refers_to_the_glyph_data_of_the_fonts_without_text() {
        let (mut fonts, font) = repository_fonts();
        let identity = fonts.slug().identity();
        let mut game_scene = GameScene::new();
        let overlay = game_scene
            .draw(
                AccessLights::ALL_SMALL,
                None,
                (1280, 960),
                ASPECT_RATIO,
                1.0,
                Some(english_source(&mut fonts, font)),
            )
            .expect("the lights are lit");
        assert_eq!(overlay.scene.len(), LIGHT_COUNT);
        assert_eq!(overlay.slug.identity(), identity);
    }

    #[test]
    fn a_frame_after_the_first_does_not_allocate() {
        let mut game_scene = GameScene::new();
        let mut draw = || {
            game_scene
                .draw(
                    AccessLights::ALL_SMALL,
                    None,
                    (1280, 960),
                    ASPECT_RATIO,
                    1.0,
                    None,
                )
                .map(|overlay| overlay.scene.len())
        };
        draw();
        let (allocations, items) = count_allocations(draw);
        assert_eq!(items, Some(LIGHT_COUNT));
        assert_eq!(allocations, 0);
    }

    #[test]
    fn a_frame_with_text_after_the_first_does_not_allocate_or_shape() {
        let (mut fonts, font) = repository_fonts();
        let mut game_scene = GameScene::new();
        let mut draw = |fonts: &mut Fonts| {
            game_scene
                .draw(
                    AccessLights::ALL_LARGE,
                    Some(VisibleMessage::SCALING),
                    (1280, 960),
                    ASPECT_RATIO,
                    1.0,
                    Some(english_source(fonts, font)),
                )
                .map(|overlay| overlay.scene.len())
        };
        draw(&mut fonts);
        let shaped = fonts.shaped();
        let (allocations, items) = count_allocations(|| draw(&mut fonts));
        assert!(items.is_some_and(|items| items > LIGHT_COUNT + LABEL_LETTERS));
        assert_eq!(allocations, 0);
        assert_eq!(fonts.shaped(), shaped);
    }
}
