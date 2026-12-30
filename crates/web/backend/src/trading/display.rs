//! Human-readable renderings of FIX messages for the browser feed.

/// Pipe-delimited human-readable FIX string.
pub fn pretty_fix(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).replace('\x01', " │ ")
}

/// Human-friendly FIX string for browser display.
///
/// Execution reports use fixed-point fields with 8 fractional digits in the
/// protocol payload, but the UI should show trimmed decimals.
pub fn pretty_fix_for_display(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    s.split('\x01')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let Some((tag, value)) = part.split_once('=') else {
                return part.to_string();
            };

            let value = match tag {
                "6" | "14" | "31" | "32" | "38" | "44" | "151" => trim_fixed_decimal(value),
                _ => value.to_string(),
            };

            format!("{tag}={value}")
        })
        .collect::<Vec<_>>()
        .join(" │ ")
}

fn trim_fixed_decimal(value: &str) -> String {
    let trimmed = value.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Short label for a FIX message.
pub fn classify_fix_msg(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    let msg_type = s
        .split('\x01')
        .find(|f| f.starts_with("35="))
        .and_then(|f| f.strip_prefix("35="))
        .unwrap_or("?");

    match msg_type {
        "8" => "◀ EXEC REPORT (8)".into(),
        "9" => "◀ CANCEL REJECT (9)".into(),
        "W" => "◀ MD SNAPSHOT (W)".into(),
        "X" => "◀ MD INCREMENTAL (X)".into(),
        "Y" => "◀ MD REJECT (Y)".into(),
        "0" => "◀ HEARTBEAT (0)".into(),
        "A" => "◀ LOGON (A)".into(),
        "5" => "◀ LOGOUT (5)".into(),
        t => format!("◀ MSG ({t})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOH: char = '\u{01}';

    #[test]
    fn pretty_fix_shows_every_field_pipe_delimited() {
        assert_eq!(
            pretty_fix(format!("8=FIX.4.2{SOH}35=D{SOH}").as_bytes()),
            "8=FIX.4.2 │ 35=D │ "
        );
    }

    #[test]
    fn pretty_fix_for_display_trims_the_fixed_point_tags_only() {
        let raw = format!(
            "8=FIX.4.2{SOH}35=8{SOH}6=0.00000000{SOH}14=100.00000000{SOH}31=123.40000000{SOH}\
             32=10.00000000{SOH}37=7{SOH}38=10.00000000{SOH}39=2{SOH}44=123.40000000{SOH}\
             54=1{SOH}55=AAPL{SOH}151=0.50000000{SOH}"
        );
        assert_eq!(
            pretty_fix_for_display(raw.as_bytes()),
            "8=FIX.4.2 │ 35=8 │ 6=0 │ 14=100 │ 31=123.4 │ 32=10 │ 37=7 │ 38=10 │ 39=2 │ \
             44=123.4 │ 54=1 │ 55=AAPL │ 151=0.5"
        );
    }

    #[test]
    fn pretty_fix_for_display_leaves_non_numeric_and_unknown_tags_alone() {
        let raw = format!("35=8{SOH}49=SERVER1{SOH}34=0007{SOH}58=text 100 with 0.500{SOH}");
        assert_eq!(
            pretty_fix_for_display(raw.as_bytes()),
            "35=8 │ 49=SERVER1 │ 34=0007 │ 58=text 100 with 0.500"
        );
    }

    #[test]
    fn pretty_fix_for_display_drops_empty_fields_and_keeps_values_without_a_tag() {
        assert_eq!(
            pretty_fix_for_display(format!("{SOH}35=D{SOH}{SOH}loose{SOH}").as_bytes()),
            "35=D │ loose"
        );
    }

    #[test]
    fn trim_fixed_decimal_removes_trailing_zeros_and_the_dot() {
        assert_eq!(trim_fixed_decimal("123.40000000"), "123.4");
        assert_eq!(trim_fixed_decimal("10.00000000"), "10");
        assert_eq!(trim_fixed_decimal("0.00000000"), "0");
        assert_eq!(trim_fixed_decimal("0.50000000"), "0.5");
        assert_eq!(trim_fixed_decimal("0."), "0");
        assert_eq!(trim_fixed_decimal(""), "0");
        assert_eq!(trim_fixed_decimal("000"), "0");
        // Quirk kept from today's code: a value without a decimal point also
        // loses its trailing zeros (the engine always sends a decimal point).
        assert_eq!(trim_fixed_decimal("100"), "1");
    }

    #[test]
    fn classify_fix_msg_labels_each_known_type() {
        for (msg_type, label) in [
            ("8", "◀ EXEC REPORT (8)"),
            ("9", "◀ CANCEL REJECT (9)"),
            ("W", "◀ MD SNAPSHOT (W)"),
            ("X", "◀ MD INCREMENTAL (X)"),
            ("Y", "◀ MD REJECT (Y)"),
            ("0", "◀ HEARTBEAT (0)"),
            ("A", "◀ LOGON (A)"),
            ("5", "◀ LOGOUT (5)"),
        ] {
            assert_eq!(
                classify_fix_msg(format!("8=FIX.4.2{SOH}35={msg_type}{SOH}").as_bytes()),
                label
            );
        }
    }

    #[test]
    fn classify_fix_msg_labels_unknown_and_missing_types() {
        assert_eq!(
            classify_fix_msg(format!("35=D{SOH}").as_bytes()),
            "◀ MSG (D)"
        );
        assert_eq!(classify_fix_msg(b"garbage"), "◀ MSG (?)");
    }
}
