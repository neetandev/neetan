//! Encoding of the joystick connectors on the sound chip ports of the PC-98 sound boards.

use common::JoystickState;

/// SSG register of parallel port A.
pub(crate) const REGISTER_PORT_A: u8 = 0x0E;
/// SSG parallel port that selects the joystick.
pub(crate) const SELECT_PORT: u8 = 1;
/// Levels of the six joystick lines without a held control.
pub(crate) const JOYSTICK_LINES_IDLE: u8 = 0x3F;

/// Joystick line of the up direction.
const LINE_UP: u8 = 0x01;
/// Joystick line of the down direction.
const LINE_DOWN: u8 = 0x02;
/// Joystick line of the left direction.
const LINE_LEFT: u8 = 0x04;
/// Joystick line of the right direction.
const LINE_RIGHT: u8 = 0x08;
/// Joystick line of trigger 1.
const LINE_TRIGGER_1: u8 = 0x10;
/// Joystick line of trigger 2.
const LINE_TRIGGER_2: u8 = 0x20;

/// Port B bit that selects joystick 1 (0) or joystick 2 (1).
const SELECT_JOYSTICK_2: u8 = 0x40;
/// Pin levels of port B while it is an input.
const PORT_B_PULL_UP: u8 = 0xFF;
/// Position of the IRQ setting in port A.
const IRQ_SETTING_SHIFT: u8 = 6;

/// Returns the active low levels of the six joystick lines in bits 0-5.
pub(crate) fn joystick_lines(state: JoystickState) -> u8 {
    [
        (state.up, LINE_UP),
        (state.down, LINE_DOWN),
        (state.left, LINE_LEFT),
        (state.right, LINE_RIGHT),
        (state.trigger1, LINE_TRIGGER_1),
        (state.trigger2, LINE_TRIGGER_2),
    ]
    .into_iter()
    .filter(|&(held, _)| held)
    .fold(JOYSTICK_LINES_IDLE, |lines, (_, line)| lines & !line)
}

/// Returns the pin levels of port A: the lines of the selected joystick and the IRQ setting.
///
/// `connectors` holds the lines of each joystick connector of the board. A joystick without a
/// connector is idle. `port_b_output` is the port B latch, or `None` while port B is an input.
pub(crate) fn port_a_pins(irq_line: u8, connectors: &[u8], port_b_output: Option<u8>) -> u8 {
    let port_b_pins = port_b_output.unwrap_or(PORT_B_PULL_UP);
    let selected = usize::from(port_b_pins & SELECT_JOYSTICK_2 != 0);
    let lines = connectors
        .get(selected)
        .copied()
        .unwrap_or(JOYSTICK_LINES_IDLE);
    let irq_setting = match irq_line {
        3 => 0,
        13 => 1,
        10 => 2,
        _ => 3,
    };
    (irq_setting << IRQ_SETTING_SHIFT) | lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_control_pulls_its_own_line_low() {
        let idle = JoystickState::default();
        #[rustfmt::skip]
        let cases = [
            (idle, 0x3F),
            (JoystickState { up: true, ..idle }, 0x3E),
            (JoystickState { down: true, ..idle }, 0x3D),
            (JoystickState { left: true, ..idle }, 0x3B),
            (JoystickState { right: true, ..idle }, 0x37),
            (JoystickState { trigger1: true, ..idle }, 0x2F),
            (JoystickState { trigger2: true, ..idle }, 0x1F),
            (JoystickState { button_c: true, run: true, select: true, ..idle }, 0x3F),
        ];
        for (state, lines) in cases {
            assert_eq!(joystick_lines(state), lines, "{state:?}");
        }
    }

    #[test]
    fn port_a_shows_the_irq_setting_in_the_upper_bits() {
        for (irq_line, value) in [(3, 0x3F), (13, 0x7F), (10, 0xBF), (12, 0xFF)] {
            let pins = port_a_pins(irq_line, &[JOYSTICK_LINES_IDLE; 2], None);
            assert_eq!(pins, value, "IRQ {irq_line}");
        }
    }

    #[test]
    fn port_b_selects_the_connector() {
        const FIRST: u8 = 0x3E;
        const SECOND: u8 = 0x1F;
        for (port_b_output, two_connectors, one_connector) in [
            (Some(0x8F), FIRST, FIRST),
            (Some(0x00), FIRST, FIRST),
            (Some(0xBF), FIRST, FIRST),
            (Some(0xCF), SECOND, JOYSTICK_LINES_IDLE),
            (Some(0x40), SECOND, JOYSTICK_LINES_IDLE),
            (None, SECOND, JOYSTICK_LINES_IDLE),
        ] {
            for (connectors, lines) in [
                ([FIRST, SECOND].as_slice(), two_connectors),
                ([FIRST].as_slice(), one_connector),
            ] {
                assert_eq!(
                    port_a_pins(3, connectors, port_b_output),
                    lines,
                    "{port_b_output:?} {connectors:?}"
                );
            }
        }
    }
}
