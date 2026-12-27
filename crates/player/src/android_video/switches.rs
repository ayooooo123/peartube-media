//! Choices read from system properties. An unset one reads as empty.
//! The `debug.` ones are set with `adb shell setprop`.

/// `debug.peartube.dv`: Dolby Vision stays on unless the value is exactly `0`.
pub(crate) fn dolby_vision_off(value: &[u8]) -> bool {
    value == b"0"
}

/// `debug.peartube.video`: the buffer trace runs only when the value is exactly `1`.
pub(crate) fn trace_on(value: &[u8]) -> bool {
    value == b"1"
}

/// `ro.build.version.sdk`: whether Android shows BT.2020 PQ drawn with OpenGL in the right colours.
///
/// Before API 33 it does not, even where EGL offers the colour space (Media3's
/// `GlUtil.isBt2020PqExtensionSupported`). From API 33 the compositor converts PQ for a display
/// without HDR10, and checks again for each frame. An unknown version counts as too old.
pub(crate) fn gl_pq_shown_right(sdk: &[u8]) -> bool {
    std::str::from_utf8(sdk)
        .ok()
        .and_then(|sdk| sdk.parse::<u32>().ok())
        .is_some_and(|sdk| sdk >= 33)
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

    #[test]
    fn gl_pq_needs_a_known_api_level_of_33_or_more() {
        for sdk in ["", "29", "32", "9", "-33", "33.0", "Tiramisu", "99999999999"] {
            assert!(!gl_pq_shown_right(sdk.as_bytes()), "{sdk:?}");
        }
        assert!(!gl_pq_shown_right(b"\xff33"), "not text");
        for sdk in ["33", "34", "100"] {
            assert!(gl_pq_shown_right(sdk.as_bytes()), "{sdk:?}");
        }
    }
}
