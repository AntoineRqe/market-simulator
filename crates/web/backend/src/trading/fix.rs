//! FIX message builders for orders sent to the engine.

use std::sync::atomic::{AtomicU32, Ordering};

// ── FIX message builders ──────────────────────────────────────────────────────

static SEQ: AtomicU32 = AtomicU32::new(1);
const SOH: char = '\x01';

pub(crate) fn next_seq() -> u32 {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn fix_now() -> String {
    chrono::Utc::now().format("%Y%m%d-%H:%M:%S").to_string()
}

pub(crate) fn checksum(raw: &str) -> String {
    let sum: u32 = raw.bytes().map(|b| b as u32).sum();
    format!("{:03}", sum % 256)
}

pub(crate) fn wrap(body: String) -> Vec<u8> {
    let begin = format!("8=FIX.4.2{SOH}");
    let blen = format!("9={}{SOH}", begin.len() + body.len());
    let raw = format!("{begin}{blen}{body}");
    let chk = checksum(&raw);
    format!("{raw}10={chk}{SOH}").into_bytes()
}

pub(crate) fn build_new_order_single(
    sender: &str,
    target: &str,
    symbol: &str,
    side: u8,
    qty: f64,
    price: f64,
    clord_id: &str,
) -> Vec<u8> {
    let now = fix_now();
    let body = format!(
        "35=D{SOH}49={sender}{SOH}56={target}{SOH}34={seq}{SOH}52={now}{SOH}\
         11={clord_id}{SOH}21=1{SOH}55={symbol}{SOH}54={side}{SOH}60={now}{SOH}\
         38={qty}{SOH}40=2{SOH}44={price:.4}{SOH}",
        seq = next_seq(),
        qty = qty as u32,
    );
    wrap(body)
}

pub(crate) fn build_order_cancel_request(
    sender: &str,
    target: &str,
    orig_clord_id: &str,
    symbol: &str,
    qty: f64,
) -> Vec<u8> {
    let now = fix_now();
    let clord_id = format!("ORD-WEB-{}", next_seq());
    let body = format!(
        "35=F{SOH}49={sender}{SOH}56={target}{SOH}34={seq}{SOH}52={now}{SOH}\
         11={clord_id}{SOH}41={orig_clord_id}{SOH}55={symbol}{SOH}38={qty}{SOH}",
        seq = next_seq(),
        qty = qty as u32,
    );
    wrap(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOH: char = '\u{01}';

    #[test]
    fn wrap_sets_the_body_length_and_a_correct_checksum() {
        let raw = String::from_utf8(wrap(format!("35=D{SOH}11=C1{SOH}"))).unwrap();
        // begin "8=FIX.4.2<SOH>" is 9 bytes; the body is 12 bytes.
        assert!(raw.starts_with(&format!("8=FIX.4.2{SOH}9=21{SOH}35=D{SOH}11=C1{SOH}")));
        let (body, tail) = raw.split_once("10=").expect("checksum tag");
        let expected: u32 = body.bytes().map(|b| b as u32).sum::<u32>() % 256;
        assert_eq!(tail, format!("{expected:03}{SOH}"));
    }

    #[test]
    fn checksum_is_the_byte_sum_modulo_256_zero_padded() {
        // "A" is 65.
        assert_eq!(checksum("A"), "065");
        // 300 = 256 + 44.
        let raw = "A".repeat(300);
        assert_eq!(checksum(&raw), "044");
    }

    #[test]
    fn new_order_single_carries_the_order_fields() {
        let raw = String::from_utf8(build_new_order_single(
            "alice", "SERVER1", "AAPL", 1, 10.0, 123.4567, "C1",
        ))
        .unwrap();
        for field in [
            "35=D", "49=alice", "56=SERVER1", "11=C1", "21=1", "55=AAPL", "54=1", "38=10",
            "40=2", "44=123.4567",
        ] {
            assert!(
                raw.contains(&format!("{field}{SOH}")),
                "missing {field:?} in {raw:?}"
            );
        }
        for tag in ["52=", "60=", "34=", "10="] {
            assert!(raw.contains(&format!("{tag}")), "missing {tag:?} in {raw:?}");
        }
    }

    #[test]
    fn new_order_single_prices_have_four_decimals_and_quantities_are_whole() {
        let raw = String::from_utf8(build_new_order_single(
            "bob", "SERVER1", "MSFT", 2, 3.9, 7.5, "C2",
        ))
        .unwrap();
        assert!(raw.contains(&format!("44=7.5000{SOH}")));
        assert!(raw.contains(&format!("38=3{SOH}")));
        assert!(raw.contains(&format!("54=2{SOH}")));
    }

    #[test]
    fn order_cancel_request_names_the_original_order() {
        let raw = String::from_utf8(build_order_cancel_request(
            "alice", "SERVER1", "C1", "AAPL", 10.0,
        ))
        .unwrap();
        for field in ["35=F", "49=alice", "56=SERVER1", "41=C1", "55=AAPL", "38=10"] {
            assert!(
                raw.contains(&format!("{field}{SOH}")),
                "missing {field:?} in {raw:?}"
            );
        }
        let clord = raw
            .split(SOH)
            .find(|f| f.starts_with("11="))
            .expect("cancel clord id");
        assert!(clord.starts_with("11=ORD-WEB-"), "{clord}");
    }

    #[test]
    fn fix_now_is_a_utc_timestamp_to_the_second() {
        let now = fix_now();
        assert_eq!(now.len(), "YYYYMMDD-HH:MM:SS".len());
        assert!(now.chars().all(|c| c.is_ascii_digit() || c == '-' || c == ':'));
    }

    #[test]
    fn next_seq_increments() {
        let a = next_seq();
        let b = next_seq();
        assert_eq!(b, a + 1);
    }
}
