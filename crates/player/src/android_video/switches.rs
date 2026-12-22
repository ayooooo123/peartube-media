//! Debug properties, set with `adb shell setprop`. An unset one reads as empty.

/// `debug.peartube.dv`: Dolby Vision stays on unless the value is exactly `0`.
pub(crate) fn dolby_vision_off(value: &[u8]) -> bool {
    value == b"0"
}

/// `debug.peartube.video`: the buffer trace runs only when the value is exactly `1`.
pub(crate) fn trace_on(value: &[u8]) -> bool {
    value == b"1"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dolby_vision_is_on_unless_the_property_is_exactly_0() {
        assert!(!dolby_vision_off(b""), "unset or empty");
        for value in ["1", "00", "0 ", " 0", "off", "false", "\0"] {
            assert!(!dolby_vision_off(value.as_bytes()), "{value:?}");
        }
        assert!(dolby_vision_off(b"0"));
    }

    #[test]
    fn the_trace_is_off_unless_the_property_is_exactly_1() {
        for value in ["", "0", "11", "true"] {
            assert!(!trace_on(value.as_bytes()), "{value:?}");
        }
        assert!(trace_on(b"1"));
    }
}
