//! The number field: a text field for a number with two step buttons.

use super::{
    context::{PointerResponse, UiContext, UiId},
    field_pointer::point_value,
    field_value::{draw_value, edit_text, place_cursor_at_end},
    focus::Navigation,
    icons::Icon,
    input::NavigationSource,
    label::Truncation,
    text_field::{FieldLook, TEXT_FIELD_LIMIT, TextFieldResponse, field_frame},
};
use crate::Rect;

/// The smallest width of a number field. A field whose placeholder needs
/// more room grows to fit it, see [`NumberField::width`].
pub const NUMBER_FIELD_WIDTH: f32 = 128.0;

/// The tolerance of the comparisons of decimal numbers in the reach of a
/// text.
const TOLERANCE: f64 = 1e-9;

/// The size of a step button inside the number field.
const STEPPER_SIZE: f32 = 24.0;

/// The space between the left edge and the text in units of the gap.
const TEXT_INSET_GAPS: f32 = 1.25;

/// The space between the text and the step-down button in units of the gap.
const TEXT_STEPPER_GAPS: f32 = 1.0;

/// The space between the step-up button and the right edge in units of the gap.
const STEPPER_INSET_GAPS: f32 = 0.5;

/// The width of a number field that the text does not take: the insets, the
/// space before the step buttons and the step buttons.
fn chrome_width(gap: f32) -> f32 {
    gap * (TEXT_INSET_GAPS + TEXT_STEPPER_GAPS + STEPPER_INSET_GAPS) + STEPPER_SIZE * 2.0
}

/// The reason why the text of a [`NumberField`] holds no number of its
/// range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumberError {
    /// The text is empty, for a key that the file does not set.
    Empty,
    /// The text is not a number in the form that typing produces.
    Invalid,
    /// The number lies below the minimum.
    BelowMinimum,
    /// The number lies above the maximum.
    AboveMaximum,
}

/// A field that edits a number as text, with a step-down and a step-up
/// button at its end.
///
/// The field edits its text like a text field. An insert happens only when
/// the whole candidate text has the form that typing produces and typing
/// more digits after it can still bring it into the range. The form is an
/// optional minus sign for a range with negative numbers, digits without a
/// leading zero and, for a number with decimals, a decimal point with at
/// most that many digits after it. Every removal happens, also in a text of
/// another form. The keyboard left and right step the cursor. The gamepad
/// left and right and the step buttons step the number down and up by the
/// step, inside the range, and place the cursor at the end. A press on a
/// step button places no cursor and starts no drag. A press on a disabled
/// step button gives the field the focus. A step from an empty field starts
/// at the fallback. A step button at the end of the range is disabled. An
/// empty field shows the placeholder, for a key that the file does not set.
/// A text that holds no number of the range draws the error edge, see
/// [`NumberField::parse`]. The field never takes cancel.
#[derive(Clone, Copy, Debug)]
pub struct NumberField<'a> {
    /// The id of the field.
    id: UiId,
    /// The text of an empty field.
    placeholder: &'a str,
    /// The smallest number.
    minimum: f64,
    /// The largest number.
    maximum: f64,
    /// The distance of one step.
    step: f64,
    /// The digits after the decimal point.
    decimals: usize,
    /// The number a step from an empty field starts at.
    fallback: Option<f64>,
    /// Whether the field draws the error edge.
    error: bool,
    /// Whether the field reacts to input.
    enabled: bool,
}

impl<'a> NumberField<'a> {
    /// A field for whole numbers from 0 up that shows `placeholder` while it
    /// is empty.
    pub fn new(id: impl Into<UiId>, placeholder: &'a str) -> Self {
        Self {
            id: id.into(),
            placeholder,
            minimum: 0.0,
            maximum: f64::from(u32::MAX),
            step: 1.0,
            decimals: 0,
            fallback: None,
            error: false,
            enabled: true,
        }
    }

    /// The same field for numbers from `minimum` to `maximum`.
    pub fn range(self, minimum: f64, maximum: f64) -> Self {
        Self {
            minimum,
            maximum: maximum.max(minimum),
            ..self
        }
    }

    /// The same field with the step `step`.
    pub fn step(self, step: f64) -> Self {
        Self { step, ..self }
    }

    /// The same field with `decimals` digits after the decimal point.
    pub fn decimals(self, decimals: usize) -> Self {
        Self { decimals, ..self }
    }

    /// The same field, which starts a step from an empty field at
    /// `fallback`, such as the inherited value. Without a fallback a step
    /// starts at the minimum.
    pub fn fallback(self, fallback: Option<f64>) -> Self {
        Self { fallback, ..self }
    }

    /// The same field with the error edge when `error` is set.
    pub fn error(self, error: bool) -> Self {
        Self { error, ..self }
    }

    /// The same field, disabled unless `enabled`. A disabled field draws
    /// dimmed, ignores input and leaves the focus ring. It takes the pointer
    /// over it, and a press on it reaches no widget after it.
    pub fn enabled(self, enabled: bool) -> Self {
        Self { enabled, ..self }
    }

    /// The number of `text` in the form that typing produces: an optional
    /// minus sign for a range with negative numbers, digits without a
    /// leading zero and, for a number with decimals, a decimal point with at
    /// most that many digits after it. `None` for an empty text or any other form, such as a plus
    /// sign or an exponent.
    fn number(&self, text: &str) -> Option<f64> {
        let unsigned = match text.strip_prefix('-') {
            Some(_) if self.minimum >= 0.0 => return None,
            Some(rest) => rest,
            None => text,
        };
        let (whole, fraction) = match unsigned.split_once('.') {
            Some(_) if self.decimals == 0 => return None,
            Some((whole, fraction)) => (whole, fraction),
            None => (unsigned, ""),
        };
        let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
        let leading_zero = whole.len() > 1 && whole.starts_with('0');
        if whole.is_empty()
            || leading_zero
            || !digits(whole)
            || !digits(fraction)
            || fraction.len() > self.decimals
        {
            return None;
        }
        text.parse::<f64>().ok().filter(|value| value.is_finite())
    }

    /// The number of `text` inside the range, or the reason why `text`
    /// holds none.
    pub fn parse(&self, text: &str) -> Result<f64, NumberError> {
        if text.is_empty() {
            return Err(NumberError::Empty);
        }
        let value = self.number(text).ok_or(NumberError::Invalid)?;
        if value < self.minimum {
            Err(NumberError::BelowMinimum)
        } else if value > self.maximum {
            Err(NumberError::AboveMaximum)
        } else {
            Ok(value)
        }
    }

    /// Whether the field flags `text` with the error edge. Without the
    /// focus every text that holds no number of the range is flagged. With
    /// the focus a text is flagged when no continuation that typing can
    /// produce reaches the range, see [`NumberField::reachable`].
    fn flagged(&self, text: &str, focused: bool) -> bool {
        if text.is_empty() {
            false
        } else if focused {
            !self.reachable(text)
        } else {
            self.parse(text).is_err()
        }
    }

    /// Whether typing more characters after `text` can produce a number of
    /// the range.
    ///
    /// The continuations of a text cover intervals of magnitudes. A text
    /// with a decimal point and `f` digits after it covers the magnitudes
    /// from its value up to the last digit that the decimals allow. A whole
    /// number `n` covers the magnitudes `n * 10^k` to `(n + 1) * 10^k - u`
    /// for `k` more digits, where `u` is the smallest step of the decimals.
    /// A lone zero takes no more digits before its decimal point. The text
    /// reaches the range when one of its intervals meets the magnitudes of
    /// the range with its sign.
    fn reachable(&self, text: &str) -> bool {
        let (negative, unsigned) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        if !unsigned.is_empty() && self.number(text).is_none() {
            return false;
        }
        if negative && self.minimum >= 0.0 {
            return false;
        }
        let (low, high) = if negative {
            ((-self.maximum).max(0.0), -self.minimum)
        } else {
            (self.minimum.max(0.0), self.maximum)
        };
        if low > high {
            return false;
        }
        let unit = 10f64.powi(-(self.decimals as i32));
        let meets = |from: f64, to: f64| from <= high + TOLERANCE && to >= low - TOLERANCE;
        if unsigned.is_empty() {
            return true;
        }
        let value: f64 = unsigned.parse().unwrap_or(0.0);
        if let Some((_, fraction)) = unsigned.split_once('.') {
            let free = 10f64.powi(-(fraction.len() as i32)) - unit;
            return meets(value, value + free.max(0.0));
        }
        let fraction_span = if self.decimals > 0 { 1.0 - unit } else { 0.0 };
        if value == 0.0 {
            return meets(0.0, fraction_span);
        }
        let mut scale = 1.0;
        while value * scale <= high + TOLERANCE {
            let top = (value + 1.0) * scale - 1.0 + fraction_span;
            if meets(value * scale, top) {
                return true;
            }
            scale *= 10.0;
        }
        false
    }

    /// The text of `value` with the digits after the decimal point.
    fn format(&self, value: f64) -> String {
        format!("{value:.precision$}", precision = self.decimals)
    }

    /// `text` after one step down or up. A step from an empty or broken
    /// text starts at the fallback or the minimum.
    fn stepped(&self, text: &str, up: bool) -> String {
        let value = match self.number(text) {
            Some(value) if up => value + self.step,
            Some(value) => value - self.step,
            None => self.fallback.unwrap_or(self.minimum),
        };
        self.format(value.clamp(self.minimum, self.maximum))
    }

    /// The width of the field: [`NUMBER_FIELD_WIDTH`], or the room that the
    /// placeholder needs beside the step buttons when it is wider. The width
    /// depends only on the placeholder. The field keeps it while the user
    /// types a value.
    pub fn width(&self, context: &mut UiContext) -> f32 {
        let theme = context.theme;
        let placeholder = context.measure(&theme.body(), self.placeholder);
        NUMBER_FIELD_WIDTH.max((placeholder + chrome_width(theme.gap)).ceil())
    }

    /// Draws the field in `rect` over `text` and returns what it did in this
    /// pass.
    pub fn show(self, context: &mut UiContext, rect: Rect, text: &mut String) -> TextFieldResponse {
        let id = self.id;
        let theme = context.theme;
        let mut response = TextFieldResponse::default();
        let steppers_right = rect.right() - theme.gap * STEPPER_INSET_GAPS;
        let step_top = rect.y + (rect.height - STEPPER_SIZE) * 0.5;
        let down_rect = Rect::new(
            steppers_right - STEPPER_SIZE * 2.0,
            step_top,
            STEPPER_SIZE,
            STEPPER_SIZE,
        );
        let up_rect = Rect::new(
            steppers_right - STEPPER_SIZE,
            step_top,
            STEPPER_SIZE,
            STEPPER_SIZE,
        );
        let value = self.number(text);
        let can_step_down = self.enabled && value.is_none_or(|value| value > self.minimum);
        let can_step_up = self.enabled && value.is_none_or(|value| value < self.maximum);
        let mut hot = [false; 2];
        let text_held = context.is_active(id);
        let mut disabled_step_pressed = false;
        for (index, (part, area, allowed, up)) in [
            ("down", down_rect, can_step_down, false),
            ("up", up_rect, can_step_up, true),
        ]
        .into_iter()
        .enumerate()
        {
            if text_held {
                continue;
            }
            if !allowed {
                disabled_step_pressed |=
                    self.enabled && context.input.left_pressed() && context.hovered(area);
                continue;
            }
            let pointer = context.button_behavior(id.child(part), area);
            hot[index] = pointer.hovered || pointer.held;
            if pointer.clicked {
                *text = self.stepped(text, up);
                response.changed = true;
                context.set_focus(id);
                place_cursor_at_end(context, id, text);
            }
        }
        let mut pointer = PointerResponse::default();
        if self.enabled {
            if context.has_focus(id) {
                let navigation = context.navigation(id);
                let gamepad = context.input.navigation_source == NavigationSource::Gamepad;
                let step = match navigation {
                    Some(Navigation::Left) if gamepad => Some(false),
                    Some(Navigation::Right) if gamepad => Some(true),
                    Some(
                        Navigation::Left
                        | Navigation::Right
                        | Navigation::Up
                        | Navigation::Down
                        | Navigation::PageUp
                        | Navigation::PageDown
                        | Navigation::Home
                        | Navigation::End
                        | Navigation::Next
                        | Navigation::Previous
                        | Navigation::PreviousTab
                        | Navigation::NextTab,
                    )
                    | None => None,
                };
                response.changed |= edit_text(
                    context,
                    id,
                    text,
                    TEXT_FIELD_LIMIT,
                    navigation.filter(|_| step.is_none()),
                    |candidate| self.reachable(candidate),
                );
                let allowed = |up: bool| if up { can_step_up } else { can_step_down };
                if let Some(up) = step.filter(|&up| allowed(up)) {
                    *text = self.stepped(text, up);
                    response.changed = true;
                    place_cursor_at_end(context, id, text);
                }
                response.submitted = context.confirmed(id);
            }
            context.text_focusable(id, rect, false);
            pointer = context.button_behavior(id, rect);
            if disabled_step_pressed {
                pointer = PointerResponse {
                    hovered: pointer.hovered,
                    ..PointerResponse::default()
                };
            }
        } else {
            context.absorb_pointer(rect);
        }
        let focused = self.enabled && context.has_focus(id);
        let focus_look = self.enabled && context.shows_focus(id);
        let invalid = self.flagged(text, focused);
        let look = FieldLook {
            focused: focus_look,
            hovered: pointer.hovered,
            error: self.error || invalid,
            enabled: self.enabled,
            read_only: false,
        };
        field_frame(context, rect, look);
        let left = rect.x + theme.gap * TEXT_INSET_GAPS;
        let right = down_rect.x - theme.gap * TEXT_STEPPER_GAPS;
        let inner = Rect::new(left, rect.y, (right - left).max(0.0), rect.height);
        if focused {
            point_value(context, id, inner, text, Truncation::End, pointer);
        }
        let color = look.text_color(context);
        draw_value(
            context,
            inner,
            text,
            self.placeholder,
            focused.then_some(id),
            color,
            Truncation::End,
        );
        let value = self.number(text);
        let can_step_down = self.enabled && value.is_none_or(|value| value > self.minimum);
        let can_step_up = self.enabled && value.is_none_or(|value| value < self.maximum);
        for (area, icon, allowed, hot) in [
            (down_rect, Icon::Down, can_step_down, hot[0]),
            (up_rect, Icon::Up, can_step_up, hot[1]),
        ] {
            let color = if !allowed {
                theme.colors.text_disabled
            } else if hot {
                context
                    .scene
                    .fill(area, theme.radius * 2.0 / 3.0, theme.colors.control_hover);
                theme.colors.text
            } else {
                theme.colors.text_dim
            };
            context.icon(area, icon, theme.icon_size, color);
        }
        if focus_look {
            context.focus_ring(rect, theme.radius);
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Instance,
        ui::{
            EditCommand, EditModifiers, NavigationSet,
            field_pointer::tests::{position_x, press_at},
            field_value::tests::ends,
            tests::{Harness, pixel, srgb},
        },
    };

    /// The area of the field.
    const FIELD: Rect = Rect::new(10.0, 10.0, NUMBER_FIELD_WIDTH, 32.0);

    /// The field of the PC-6000 composite phase from 0 to 3.
    fn phase() -> NumberField<'static> {
        NumberField::new("phase", "Not set").range(0.0, 3.0)
    }

    /// Verifies that a short placeholder keeps the smallest width and that a long one widens the field to fit beside the step buttons.
    #[test]
    fn a_long_placeholder_widens_the_field() {
        let mut harness = Harness::new();
        let (short, long, measured) = harness.frame(|context| {
            let long_text = "Built-in default: 0.25";
            let style = context.theme.body();
            (
                phase().width(context),
                NumberField::new("phase", long_text).width(context),
                context.measure(&style, long_text),
            )
        });
        assert_eq!(short, NUMBER_FIELD_WIDTH);
        assert!(long > NUMBER_FIELD_WIDTH, "{long}");
        let theme = &harness.theme;
        let inner = long - chrome_width(theme.gap);
        assert!(inner >= measured, "{inner} {measured}");
    }

    /// Verifies that a field at its width draws its whole placeholder left
    /// of the step buttons, with a short and with a long placeholder.
    #[test]
    fn the_width_fits_the_whole_placeholder_beside_the_steppers() {
        for placeholder in ["Not set", "Built-in default: 0", "Settings default: 0.25"] {
            let mut harness = Harness::new();
            let field = NumberField::new("phase", placeholder).range(0.0, 3.0);
            let width = harness.frame(|context| {
                let width = field.width(context);
                let mut text = String::new();
                field.show(context, Rect::new(0.0, 0.0, width, 32.0), &mut text);
                width
            });
            let theme = &harness.theme;
            let text_right = width
                - theme.gap * STEPPER_INSET_GAPS
                - STEPPER_SIZE * 2.0
                - theme.gap * TEXT_STEPPER_GAPS;
            let glyphs: Vec<[f32; 4]> = harness
                .scene
                .instances()
                .iter()
                .filter(|instance| instance.kind[0] == Instance::KIND_GLYPH)
                .map(|instance| instance.rect)
                .filter(|rect| rect[0] < text_right)
                .collect();
            let characters = placeholder
                .chars()
                .filter(|character| !character.is_whitespace())
                .count();
            assert_eq!(glyphs.len(), characters, "{placeholder} at {width}");
            let right = glyphs
                .iter()
                .map(|rect| rect[0] + rect[2])
                .fold(0.0, f32::max);
            assert!(
                right <= text_right + 0.5,
                "{placeholder}: {right} {text_right}"
            );
        }
    }

    /// Draws `field` over `text` with a neighbor on each side.
    fn draw(harness: &mut Harness, field: NumberField, text: &mut String) -> TextFieldResponse {
        harness.frame(|context| {
            let response = field.show(context, FIELD, text);
            for (index, x) in [-200.0, 300.0].into_iter().enumerate() {
                context.focusable(
                    UiId::from("neighbor").indexed(index),
                    Rect::new(x, FIELD.y, 100.0, FIELD.height),
                    NavigationSet::EMPTY,
                );
            }
            response
        })
    }

    #[test]
    fn gamepad_left_and_right_step_inside_the_range() {
        let mut harness = Harness::new();
        let mut text = String::from("2");
        harness.state.set_focus(UiId::from("phase"));
        draw(&mut harness, phase(), &mut text);
        harness.navigate_gamepad(Navigation::Right);
        assert!(draw(&mut harness, phase(), &mut text).changed);
        assert_eq!(text, "3");
        harness.navigate_gamepad(Navigation::Right);
        assert!(!draw(&mut harness, phase(), &mut text).changed);
        assert_eq!(text, "3");
        assert_eq!(harness.state.focused(), Some(UiId::from("phase")));
        for _ in 0..5 {
            harness.navigate_gamepad(Navigation::Left);
            draw(&mut harness, phase(), &mut text);
        }
        assert_eq!(text, "0");
        assert_eq!(harness.state.focused(), Some(UiId::from("phase")));
    }

    #[test]
    fn digits_type_and_other_characters_are_dropped() {
        let mut harness = Harness::new();
        let mut text = String::new();
        let year = NumberField::new("phase", "Not set").range(0.0, 9999.0);
        harness.state.set_focus(UiId::from("phase"));
        draw(&mut harness, year, &mut text);
        assert!(harness.state.wants_text_input());
        harness.input.text.push_str("19a9-6.5");
        draw(&mut harness, year, &mut text);
        assert_eq!(text, "1996");
        harness.input.text.push('7');
        assert!(!draw(&mut harness, year, &mut text).changed);
        harness.input.backspace = true;
        draw(&mut harness, year, &mut text);
        assert_eq!(text, "199");

        let mut volume = String::new();
        let field = NumberField::new("phase", "Not set")
            .range(0.0, 1.0)
            .step(0.1)
            .decimals(1);
        harness.input.text.push_str("0.75");
        draw(&mut harness, field, &mut volume);
        assert_eq!(volume, "0.7");
        harness.navigate_gamepad(Navigation::Right);
        draw(&mut harness, field, &mut volume);
        assert_eq!(volume, "0.8");
    }

    #[test]
    fn a_step_from_an_empty_field_starts_at_the_fallback() {
        let mut harness = Harness::new();
        let mut text = String::new();
        let field = phase().fallback(Some(2.0));
        harness.state.set_focus(UiId::from("phase"));
        draw(&mut harness, field, &mut text);
        harness.navigate_gamepad(Navigation::Right);
        draw(&mut harness, field, &mut text);
        assert_eq!(text, "2");
        let mut text = String::new();
        harness.navigate_gamepad(Navigation::Left);
        draw(&mut harness, phase(), &mut text);
        assert_eq!(text, "0");
    }

    #[test]
    fn the_step_buttons_step_and_focus_the_field() {
        let mut harness = Harness::new();
        let mut text = String::from("1");
        let up = (FIELD.right() - 4.0 - STEPPER_SIZE * 0.5, FIELD.center().1);
        draw(&mut harness, phase(), &mut text);
        harness.press(up.0, up.1);
        draw(&mut harness, phase(), &mut text);
        harness.release();
        assert!(draw(&mut harness, phase(), &mut text).changed);
        assert_eq!(text, "2");
        assert_eq!(harness.state.focused(), Some(UiId::from("phase")));
    }

    #[test]
    fn cancel_passes_the_field() {
        let mut harness = Harness::new();
        let mut text = String::from("1");
        harness.state.set_focus(UiId::from("phase"));
        draw(&mut harness, phase(), &mut text);
        harness.input.cancel = true;
        let cancelled = harness.frame(|context| {
            phase().show(context, FIELD, &mut text);
            context.cancelled()
        });
        assert!(cancelled);
        assert_eq!(text, "1");
    }

    #[test]
    fn a_disabled_field_ignores_input_and_draws_dimmed() {
        let mut harness = Harness::new();
        let mut text = String::from("1996");
        let field = NumberField::new("year", "Not set").enabled(false);
        harness.navigate(Navigation::Next);
        harness.frame(|context| field.show(context, FIELD, &mut text));
        assert_eq!(harness.state.focused(), None);
        let pixels = harness.render();
        let inside = pixel(
            &pixels,
            harness.viewport.width,
            FIELD.x + 4.0,
            FIELD.center().1,
        );
        assert!(inside[3] < 255, "{inside:?}");
    }

    #[test]
    fn a_hovered_step_draws_its_fill() {
        let mut harness = Harness::new();
        let mut text = String::from("1");
        let up = (FIELD.right() - 4.0 - STEPPER_SIZE * 0.5, FIELD.center().1);
        harness.mouse(up.0, up.1);
        draw(&mut harness, phase(), &mut text);
        let pixels = harness.render();
        let corner = pixel(
            &pixels,
            harness.viewport.width,
            up.0 - STEPPER_SIZE * 0.5 + 3.0,
            up.1 - STEPPER_SIZE * 0.5 + 3.0,
        );
        assert_eq!(corner, srgb(harness.theme.colors.control_hover));
    }

    #[test]
    fn parse_reports_the_value_or_the_reason() {
        let field = NumberField::new("volume", "Not set")
            .range(0.0, 1.0)
            .decimals(1);
        assert_eq!(field.parse("0.5"), Ok(0.5));
        assert_eq!(field.parse("1"), Ok(1.0));
        assert_eq!(field.parse(""), Err(NumberError::Empty));
        assert_eq!(field.parse("2"), Err(NumberError::AboveMaximum));
        for broken in [
            "+1", "1e0", "0.55", ".5", "-0.5", "inf", "NaN", " 1", "1 ", "0x1",
        ] {
            assert_eq!(field.parse(broken), Err(NumberError::Invalid), "{broken}");
        }
        let year = NumberField::new("year", "Not set").range(1980.0, 2000.0);
        assert_eq!(year.parse("199"), Err(NumberError::BelowMinimum));
        assert_eq!(year.parse("1996.0"), Err(NumberError::Invalid));
        let signed = NumberField::new("offset", "Not set").range(-3.0, 3.0);
        assert_eq!(signed.parse("-3"), Ok(-3.0));
        assert_eq!(signed.parse("-4"), Err(NumberError::BelowMinimum));
        assert_eq!(signed.parse("-"), Err(NumberError::Invalid));
    }

    #[test]
    fn negative_ranges_type_symmetrically() {
        let mut harness = Harness::new();
        let field = NumberField::new("phase", "Not set").range(-3.0, 3.0);
        harness.state.set_focus(UiId::from("phase"));
        let mut text = String::new();
        draw(&mut harness, field, &mut text);
        harness.input.text.push_str("-9");
        draw(&mut harness, field, &mut text);
        assert_eq!(text, "-");
        harness.input.text.push_str("2+e");
        draw(&mut harness, field, &mut text);
        assert_eq!(text, "-2");
        harness.navigate_gamepad(Navigation::Left);
        draw(&mut harness, field, &mut text);
        assert_eq!(text, "-3");
        let mut text = String::new();
        harness.input.text.push_str("9-1");
        draw(&mut harness, field, &mut text);
        assert_eq!(text, "-1");
    }

    #[test]
    fn a_focused_field_flags_only_a_text_that_typing_cannot_bring_into_range() {
        let teens = NumberField::new("age", "Not set").range(10.0, 20.0);
        assert!(teens.flagged("3", true));
        assert!(!teens.flagged("2", true));
        assert!(teens.flagged("21", true));
        assert!(!teens.flagged("1", true));
        assert!(teens.flagged("1", false));
        assert!(!teens.flagged("", false));

        let pair = NumberField::new("ratio", "Not set")
            .range(1.0, 2.0)
            .decimals(1);
        assert!(pair.flagged("0", true));
        assert!(pair.flagged("0.5", true));
        assert!(!pair.flagged("1.", true));
        assert!(!pair.flagged("1.5", true));
        assert!(pair.flagged("2.5", true));

        let volume = NumberField::new("volume", "Not set")
            .range(0.0, 1.0)
            .decimals(1);
        assert!(!volume.flagged("0", true));
        assert!(!volume.flagged("0.", true));
        assert!(volume.flagged("01", true));

        let negative = NumberField::new("depth", "Not set").range(-20.0, -10.0);
        assert!(negative.flagged("-5", true));
        assert!(!negative.flagged("-", true));
        assert!(!negative.flagged("-2", true));
        assert!(!negative.flagged("-1", true));
        assert!(negative.flagged("-30", true));
        assert!(negative.flagged("1", true));
        assert!(negative.flagged("-2", false));

        let signed = NumberField::new("offset", "Not set").range(-3.0, 3.0);
        assert!(!signed.flagged("-", true));
        assert!(!signed.flagged("-3", true));
        assert!(signed.flagged("-5", true));
        assert!(signed.flagged("4", true));
        assert!(signed.flagged("+1", true));
        assert!(signed.flagged("-", false));

        let year = NumberField::new("year", "Not set").range(1980.0, 2000.0);
        assert!(!year.flagged("19", true));
        assert!(!year.flagged("2", true));
        assert!(year.flagged("3", true));
        assert!(year.flagged("2001", true));
    }

    #[test]
    fn a_focused_field_typing_a_valid_number_keeps_its_edge() {
        let mut harness = Harness::new();
        let mut text = String::from("19");
        let field = NumberField::new("year", "Not set").range(1980.0, 2000.0);
        harness.state.set_focus(UiId::from("year"));
        harness.frame(|context| field.show(context, FIELD, &mut text));
        let pixels = harness.render();
        let edge = pixel(
            &pixels,
            harness.viewport.width,
            FIELD.x + 30.0,
            FIELD.y + 0.5,
        );
        assert_eq!(edge, srgb(harness.theme.colors.accent));
    }

    #[test]
    fn a_text_outside_the_range_draws_the_error_edge() {
        let theme = Harness::new().theme;
        for (text, edge) in [
            ("1", theme.colors.danger_text),
            ("15", theme.colors.control_edge),
            ("", theme.colors.control_edge),
        ] {
            let mut harness = Harness::new();
            let mut text = text.to_owned();
            let field = NumberField::new("year", "Not set").range(10.0, 20.0);
            harness.frame(|context| field.show(context, FIELD, &mut text));
            let pixels = harness.render();
            let width = harness.viewport.width;
            assert_eq!(
                pixel(&pixels, width, FIELD.x + 30.0, FIELD.y + 0.5),
                srgb(edge),
                "{text}"
            );
        }
    }

    /// The field of a year from 0 to 9999.
    fn year() -> NumberField<'static> {
        NumberField::new("phase", "Not set").range(0.0, 9999.0)
    }

    /// Types `typed` into `field` over `text`.
    fn typing(harness: &mut Harness, field: NumberField, text: &mut String, typed: &str) {
        harness.input.text.push_str(typed);
        draw(harness, field, text);
    }

    /// Sends the keyboard `navigation` to `field` over `text`.
    fn key(harness: &mut Harness, field: NumberField, text: &mut String, navigation: Navigation) {
        harness.navigate(navigation);
        draw(harness, field, text);
    }

    /// Pastes the clipboard text `pasted` into `field` over `text`.
    fn paste(
        harness: &mut Harness,
        field: NumberField,
        text: &mut String,
        pasted: &str,
    ) -> TextFieldResponse {
        harness.input.paste.push_str(pasted);
        draw(harness, field, text)
    }

    /// Sends the edit command `command` to `field` over `text`.
    fn command(
        harness: &mut Harness,
        field: NumberField,
        text: &mut String,
        command: EditCommand,
    ) -> TextFieldResponse {
        harness.input.edit = Some(command);
        draw(harness, field, text)
    }

    /// A harness with the focus on the field after one pass of `field`
    /// over `text`.
    fn focused(field: NumberField, text: &mut String) -> Harness {
        let mut harness = Harness::new();
        harness.state.set_focus(UiId::from("phase"));
        draw(&mut harness, field, text);
        harness
    }

    #[test]
    fn keyboard_left_and_right_step_the_cursor() {
        let mut text = String::from("1996");
        let mut harness = focused(year(), &mut text);
        key(&mut harness, year(), &mut text, Navigation::Left);
        key(&mut harness, year(), &mut text, Navigation::Left);
        assert_eq!(text, "1996");
        harness.input.backspace = true;
        draw(&mut harness, year(), &mut text);
        assert_eq!(text, "196");
        key(&mut harness, year(), &mut text, Navigation::Right);
        typing(&mut harness, year(), &mut text, "8");
        assert_eq!(text, "1986");
        key(&mut harness, year(), &mut text, Navigation::Home);
        harness.input.edit = Some(EditCommand::DeleteForward);
        assert!(draw(&mut harness, year(), &mut text).changed);
        assert_eq!(text, "986");
        assert_eq!(harness.state.focused(), Some(UiId::from("phase")));
    }

    #[test]
    fn a_gamepad_step_places_the_cursor_at_the_end() {
        let mut text = String::from("19");
        let mut harness = focused(year(), &mut text);
        key(&mut harness, year(), &mut text, Navigation::Home);
        harness.navigate_gamepad(Navigation::Right);
        assert!(draw(&mut harness, year(), &mut text).changed);
        assert_eq!(text, "20");
        typing(&mut harness, year(), &mut text, "0");
        assert_eq!(text, "200");
        key(&mut harness, year(), &mut text, Navigation::Home);
        harness.navigate_gamepad(Navigation::Left);
        draw(&mut harness, year(), &mut text);
        typing(&mut harness, year(), &mut text, "1");
        assert_eq!(text, "1991");
    }

    /// Verifies that the rule of the field judges the whole text after an
    /// insert in the middle, a decimal point and a minus sign.
    #[test]
    fn an_insert_in_the_middle_passes_the_rule_of_the_whole_text() {
        let byte = NumberField::new("phase", "Not set").range(0.0, 255.0);
        let mut text = String::from("25");
        let mut harness = focused(byte, &mut text);
        key(&mut harness, byte, &mut text, Navigation::Left);
        typing(&mut harness, byte, &mut text, "9");
        assert_eq!(text, "25");
        typing(&mut harness, byte, &mut text, "1");
        assert_eq!(text, "215");
        typing(&mut harness, byte, &mut text, ".-");
        assert_eq!(text, "215");
        key(&mut harness, byte, &mut text, Navigation::Home);
        typing(&mut harness, byte, &mut text, "0");
        assert_eq!(text, "215");

        let ratio = NumberField::new("phase", "Not set")
            .range(0.0, 10.0)
            .decimals(2);
        let mut text = String::from("15");
        let mut harness = focused(ratio, &mut text);
        key(&mut harness, ratio, &mut text, Navigation::Left);
        typing(&mut harness, ratio, &mut text, ".");
        assert_eq!(text, "1.5");
        typing(&mut harness, ratio, &mut text, ".");
        assert_eq!(text, "1.5");
        typing(&mut harness, ratio, &mut text, "2");
        assert_eq!(text, "1.25");
        typing(&mut harness, ratio, &mut text, "3");
        assert_eq!(text, "1.25");
        key(&mut harness, ratio, &mut text, Navigation::Home);
        typing(&mut harness, ratio, &mut text, "1");
        assert_eq!(text, "1.25");

        let signed = NumberField::new("phase", "Not set").range(-3.0, 3.0);
        let mut text = String::from("2");
        let mut harness = focused(signed, &mut text);
        typing(&mut harness, signed, &mut text, "-");
        assert_eq!(text, "2");
        key(&mut harness, signed, &mut text, Navigation::Home);
        typing(&mut harness, signed, &mut text, "-");
        assert_eq!(text, "-2");
        typing(&mut harness, signed, &mut text, "-");
        assert_eq!(text, "-2");
    }

    /// Verifies that a typed text replaces the selection only when the
    /// whole candidate passes the rule.
    #[test]
    fn typed_digits_replace_the_selection_under_the_rule() {
        let mut text = String::from("1996");
        let mut harness = focused(year(), &mut text);
        harness.input.edit = Some(EditCommand::SelectAll);
        draw(&mut harness, year(), &mut text);
        typing(&mut harness, year(), &mut text, "x");
        assert_eq!(text, "1996");
        typing(&mut harness, year(), &mut text, "2");
        assert_eq!(text, "2");
    }

    /// Verifies that a removal that leaves a value outside the range
    /// happens and draws the error edge, and that removals can always empty
    /// the field.
    #[test]
    fn a_removal_may_leave_a_value_outside_the_range() {
        let teens = NumberField::new("phase", "Not set").range(10.0, 20.0);
        let mut text = String::from("15");
        let mut harness = focused(teens, &mut text);
        key(&mut harness, teens, &mut text, Navigation::Home);
        harness.input.edit = Some(EditCommand::DeleteForward);
        assert!(draw(&mut harness, teens, &mut text).changed);
        assert_eq!(text, "5");
        assert!(teens.flagged(&text, true));
        let pixels = harness.render();
        let edge = pixel(
            &pixels,
            harness.viewport.width,
            FIELD.x + 30.0,
            FIELD.y + 0.5,
        );
        assert_eq!(edge, srgb(harness.theme.colors.danger_text));
        typing(&mut harness, teens, &mut text, "3");
        assert_eq!(text, "5");
        harness.input.edit = Some(EditCommand::DeleteForward);
        draw(&mut harness, teens, &mut text);
        assert!(text.is_empty());

        let ratio = NumberField::new("phase", "Not set")
            .range(0.0, 10.0)
            .decimals(1);
        let mut text = String::from("1.5");
        let mut harness = focused(ratio, &mut text);
        key(&mut harness, ratio, &mut text, Navigation::Home);
        harness.input.edit = Some(EditCommand::DeleteForward);
        draw(&mut harness, ratio, &mut text);
        assert_eq!(text, ".5");
        assert!(ratio.flagged(&text, true));
        for _ in 0..2 {
            harness.input.edit = Some(EditCommand::DeleteForward);
            draw(&mut harness, ratio, &mut text);
        }
        assert!(text.is_empty());
    }

    /// Verifies that a removal edits a text of another form: Backspace and Delete each take one
    /// character of it.
    #[test]
    fn a_removal_edits_a_broken_text() {
        let mut text = String::from("19xx");
        let mut harness = focused(year(), &mut text);
        harness.input.backspace = true;
        assert!(draw(&mut harness, year(), &mut text).changed);
        assert_eq!(text, "19x");
        key(&mut harness, year(), &mut text, Navigation::Home);
        harness.input.edit = Some(EditCommand::DeleteForward);
        assert!(draw(&mut harness, year(), &mut text).changed);
        assert_eq!(text, "9x");
    }

    /// Verifies that the insert rule takes the texts in the form that typing produces whose
    /// continuations can reach the range, and no text of another form.
    #[test]
    fn the_insert_rule_takes_texts_of_the_form_that_can_reach_the_range() {
        let ratio = NumberField::new("ratio", "Not set")
            .range(-1.0, 2.0)
            .decimals(1);
        for text in ["", "-", "1", "1.", "1.5", "-0.5", "-1", "0"] {
            assert!(ratio.reachable(text), "{text}");
        }
        for text in [".5", "01", "3", "-2", "2.5"] {
            assert!(!ratio.reachable(text), "{text}");
        }
        for text in ["1.55", "1..", "1-", "--1", "+1", "1e0", "a", " 1", "1.5."] {
            assert!(!ratio.reachable(text), "{text}");
        }
        let whole = NumberField::new("year", "Not set").range(0.0, 2000.0);
        assert!(!whole.reachable("-1"));
        assert!(!whole.reachable("1."));
        assert!(whole.reachable("19"));
    }

    /// Verifies that a paste into an empty field and over a selection passes the rule of the
    /// whole text, takes the first line and drops control characters.
    #[test]
    fn a_paste_passes_the_rule_of_the_whole_text() {
        let mut text = String::new();
        let mut harness = focused(year(), &mut text);
        assert!(paste(&mut harness, year(), &mut text, "1996").changed);
        assert_eq!(text, "1996");
        command(&mut harness, year(), &mut text, EditCommand::SelectAll);
        assert!(paste(&mut harness, year(), &mut text, "20\t01\r\n1999").changed);
        assert_eq!(text, "2001");
    }

    /// Verifies that a paste that the rule rejects leaves the text and the selection.
    #[test]
    fn a_rejected_paste_leaves_the_text() {
        let mut text = String::from("1996");
        let mut harness = focused(year(), &mut text);
        for pasted in ["19x6", "12345", "-1", " 1"] {
            assert!(!paste(&mut harness, year(), &mut text, pasted).changed);
            assert_eq!(text, "1996");
        }
        command(&mut harness, year(), &mut text, EditCommand::SelectAll);
        assert!(!paste(&mut harness, year(), &mut text, "0123").changed);
        assert_eq!(text, "1996");
        assert!(paste(&mut harness, year(), &mut text, "7").changed);
        assert_eq!(text, "7");
    }

    /// Verifies that copy and cut take the selection of a number field and that cut may empty
    /// it.
    #[test]
    fn copy_and_cut_take_the_selection_of_a_number() {
        let mut text = String::from("1996");
        let mut harness = focused(year(), &mut text);
        assert!(!command(&mut harness, year(), &mut text, EditCommand::Cut).changed);
        assert_eq!(harness.state.take_copied(), None);
        key(&mut harness, year(), &mut text, Navigation::Left);
        harness.navigate_with(
            Navigation::Home,
            EditModifiers {
                extend: true,
                ..EditModifiers::default()
            },
        );
        draw(&mut harness, year(), &mut text);
        command(&mut harness, year(), &mut text, EditCommand::Copy);
        assert_eq!(harness.state.take_copied(), Some("199"));
        assert_eq!(text, "1996");
        command(&mut harness, year(), &mut text, EditCommand::SelectAll);
        assert!(command(&mut harness, year(), &mut text, EditCommand::Cut).changed);
        assert!(text.is_empty());
        assert_eq!(harness.state.take_copied(), Some("1996"));
        assert_eq!(harness.state.take_copied(), None);
    }

    /// The x in logical units of the byte offset `offset` of `text` in the
    /// field with the scroll offset of the last pass.
    fn text_x(harness: &mut Harness, text: &str, offset: usize) -> f32 {
        let inner_x = FIELD.x + harness.theme.gap * TEXT_INSET_GAPS;
        position_x(harness, inner_x, text, offset)
    }

    /// The centers of the step-down and the step-up button.
    fn step_centers(harness: &Harness) -> [(f32, f32); 2] {
        let right = FIELD.right() - harness.theme.gap * STEPPER_INSET_GAPS;
        let y = FIELD.center().1;
        [
            (right - STEPPER_SIZE * 1.5, y),
            (right - STEPPER_SIZE * 0.5, y),
        ]
    }

    /// Verifies that a press in the text of an unfocused field focuses it and places the cursor,
    /// that a drag selects digits and that typed digits replace them under the rule.
    #[test]
    fn a_press_in_the_text_places_the_cursor_and_a_drag_selects() {
        let mut harness = Harness::new();
        let mut text = String::from("1996");
        draw(&mut harness, year(), &mut text);
        let x = text_x(&mut harness, &text, 2);
        press_at(&mut harness, x, FIELD.center().1, |harness| {
            draw(harness, year(), &mut text)
        });
        assert_eq!(harness.state.focused(), Some(UiId::from("phase")));
        assert_eq!(ends(&harness), (2, 2));
        let x = text_x(&mut harness, &text, 4) + 30.0;
        harness.mouse(x, FIELD.center().1);
        draw(&mut harness, year(), &mut text);
        assert_eq!(ends(&harness), (2, 4));
        harness.release();
        assert!(!draw(&mut harness, year(), &mut text).changed);
        typing(&mut harness, year(), &mut text, "7");
        assert_eq!(text, "197");
    }

    /// Verifies that a press on a step button places no cursor and starts no drag, that its
    /// click steps the number and places the cursor at the end, and that a drag from the text
    /// released over a step button steps nothing.
    #[test]
    fn a_press_on_a_step_button_places_no_cursor() {
        let mut text = String::from("1996");
        let mut harness = focused(year(), &mut text);
        key(&mut harness, year(), &mut text, Navigation::Home);
        let [down, up] = step_centers(&harness);
        press_at(&mut harness, up.0, up.1, |harness| {
            draw(harness, year(), &mut text)
        });
        assert_eq!(ends(&harness), (0, 0));
        let x = text_x(&mut harness, &text, 2);
        harness.mouse(x, up.1);
        draw(&mut harness, year(), &mut text);
        assert_eq!(ends(&harness), (0, 0));
        harness.mouse(up.0, up.1);
        draw(&mut harness, year(), &mut text);
        harness.release();
        assert!(draw(&mut harness, year(), &mut text).changed);
        assert_eq!(text, "1997");
        assert_eq!(ends(&harness), (4, 4));
        press_at(&mut harness, down.0, down.1, |harness| {
            draw(harness, year(), &mut text)
        });
        harness.release();
        draw(&mut harness, year(), &mut text);
        assert_eq!(text, "1996");

        let x = text_x(&mut harness, &text, 1);
        press_at(&mut harness, x, FIELD.center().1, |harness| {
            draw(harness, year(), &mut text)
        });
        harness.mouse(down.0, down.1);
        draw(&mut harness, year(), &mut text);
        harness.release();
        assert!(!draw(&mut harness, year(), &mut text).changed);
        assert_eq!(text, "1996");
        assert_eq!(ends(&harness), (1, 4));
    }

    /// Verifies that a press on a disabled step button gives the field the focus, places no
    /// cursor and starts no drag, also on a focused field with the cursor at the start, and that
    /// its release steps nothing.
    #[test]
    fn a_press_on_a_disabled_step_button_only_focuses_the_field() {
        let mut harness = Harness::new();
        let mut text = String::from("9999");
        draw(&mut harness, year(), &mut text);
        assert_eq!(harness.state.focused(), None);
        let [_, up] = step_centers(&harness);
        press_at(&mut harness, up.0, up.1, |harness| {
            draw(harness, year(), &mut text)
        });
        assert_eq!(harness.state.focused(), Some(UiId::from("phase")));
        assert_eq!(ends(&harness), (4, 4));
        let x = text_x(&mut harness, &text, 1);
        harness.mouse(x, FIELD.center().1);
        draw(&mut harness, year(), &mut text);
        assert_eq!(ends(&harness), (4, 4));
        harness.release();
        assert!(!draw(&mut harness, year(), &mut text).changed);
        assert_eq!(text, "9999");
        assert_eq!(ends(&harness), (4, 4));

        key(&mut harness, year(), &mut text, Navigation::Home);
        assert_eq!(ends(&harness), (0, 0));
        press_at(&mut harness, up.0, up.1, |harness| {
            draw(harness, year(), &mut text)
        });
        assert_eq!(ends(&harness), (0, 0));
        harness.release();
        assert!(!draw(&mut harness, year(), &mut text).changed);
        assert_eq!(text, "9999");
        assert_eq!(ends(&harness), (0, 0));
    }
}
