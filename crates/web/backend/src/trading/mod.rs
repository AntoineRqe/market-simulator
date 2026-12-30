//! Order lifecycle: submission, cancellation and execution handling.

pub mod display;
pub mod fix;
pub mod idempotency;

use sha2::{Digest, Sha256};

pub(crate) fn order_idempotency_key(sender_id: &str, clord_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sender_id.as_bytes());
    hasher.update(b"/");
    hasher.update(clord_id.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub(crate) fn order_request_hash(
    sender_id: &str,
    clord_id: &str,
    symbol: &str,
    side: &str,
    qty: f64,
    price: f64,
    target_id: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sender_id.as_bytes());
    hasher.update(b"|");
    hasher.update(clord_id.as_bytes());
    hasher.update(b"|");
    hasher.update(symbol.as_bytes());
    hasher.update(b"|");
    hasher.update(side.as_bytes());
    hasher.update(b"|");
    hasher.update(format!("{qty:.10}").as_bytes());
    hasher.update(b"|");
    hasher.update(format!("{price:.10}").as_bytes());
    hasher.update(b"|");
    hasher.update(target_id.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// BUY balance rule: `tokens` minus the notional already reserved by pending BUY
/// orders must cover `qty * price`, within a `1e-9` tolerance. A non-finite or
/// non-positive notional is not checked here (the caller skips it, as today).
/// `Err` carries `(required, available)` as the rejection message prints them.
#[allow(dead_code)] // wired into `Trading::submit` in R5b
pub(crate) fn buy_check(
    tokens: f64,
    reserved_buy_notional: f64,
    qty: f64,
    price: f64,
) -> Result<(), (f64, f64)> {
    let required_notional = qty * price;
    if !required_notional.is_finite() || required_notional <= 0.0 {
        return Ok(());
    }
    let available_tokens = tokens - reserved_buy_notional;
    if available_tokens + 1e-9 < required_notional {
        return Err((required_notional, available_tokens.max(0.0)));
    }
    Ok(())
}

/// SELL holdings rule: `owned_qty` minus the quantity already reserved by pending
/// SELL orders for the symbol must cover `qty`, within a `1e-9` tolerance.
/// `Err` carries `(required, available)` as the rejection message prints them.
#[allow(dead_code)] // wired into `Trading::submit` in R5b
pub(crate) fn sell_check(
    owned_qty: f64,
    reserved_sell_qty: f64,
    qty: f64,
) -> Result<(), (f64, f64)> {
    let available_qty = (owned_qty - reserved_sell_qty).max(0.0);
    if available_qty + 1e-9 < qty {
        return Err((qty, available_qty));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Vectors captured from today's (pre-move) implementation and cross-checked
    // against an independent SHA-256 of the same byte layout.
    const CASES: [(&str, &str, &str, &str, f64, f64, &str, &str, &str); 5] = [
        (
            "alice", "ORD-1", "aapl", "1", 10.0, 123.456789012345, "SERVER1",
            "3a479fe3caddc4b0fd8afc8b75253b64045d9164e63d1e54feb352eab145f6fe",
            "308358360c08825fc2eeabb70f5e3be851698ffd7491b46aa20a3f7669c20a5e",
        ),
        (
            "BOB", "C-ü-2", "MSFT", "2", 0.1, 7.0, "SERVER1",
            "3c4c495a0354802331185a844dc561bbdd3908116eb608a7caefc998201561c3",
            "2bd3ae1ea1cec8a2cbc8cfa7b916ef69eade0c023e0a76040c53c9b6ae6bb49b",
        ),
        (
            "alice", "ORD-1", "AAPL", "1", 10.0, 123.456789012345, "SERVER1",
            "3a479fe3caddc4b0fd8afc8b75253b64045d9164e63d1e54feb352eab145f6fe",
            "a7be8d0ea89c5036cfe1342555cb06a5d8dd686d609c185bf530090536937635",
        ),
        (
            "", "", "", "", 0.0, 0.0, "",
            "8a5edab282632443219e051e4ade2d1d5bbc671c781051bf1437897cbdfea0f1",
            "9a35e9f7316ec0202a480b22a210605c691c47ff184a6ad8a62da0d924d24a1b",
        ),
        (
            "BROWSER", "X", "TSLA", "2", 1e-9, 1e21, "SERVER2",
            "9eed33260ee5793d1d5c148c7d0d1498a2c1e2a4289a01c38ad69db942965b0b",
            "881fe3aec18a93e0767a442c9e01830818766eb6cdc097f83d2f3e4da90f7e86",
        ),
    ];

    #[test]
    fn order_idempotency_key_matches_the_captured_vectors() {
        for (sender, clord_id, .., key, _) in CASES {
            assert_eq!(order_idempotency_key(sender, clord_id), key, "{sender}/{clord_id}");
        }
    }

    #[test]
    fn order_request_hash_matches_the_captured_vectors() {
        for (sender, clord_id, symbol, side, qty, price, target, _, hash) in CASES {
            assert_eq!(
                order_request_hash(sender, clord_id, symbol, side, qty, price, target),
                hash,
                "{sender}/{clord_id}/{symbol}/{side}/{qty}/{price}/{target}"
            );
        }
    }

    #[test]
    fn hashes_are_deterministic() {
        assert_eq!(
            order_request_hash("a", "b", "c", "1", 1.0, 2.0, "d"),
            order_request_hash("a", "b", "c", "1", 1.0, 2.0, "d")
        );
        assert_ne!(
            order_request_hash("a", "b", "c", "1", 1.0, 2.0, "d"),
            order_request_hash("a", "b", "c", "2", 1.0, 2.0, "d")
        );
    }

    #[test]
    fn buy_check_accepts_when_tokens_cover_the_order() {
        assert_eq!(buy_check(1_000.0, 0.0, 10.0, 5.0), Ok(()));
        assert_eq!(buy_check(1_000.0, 900.0, 10.0, 10.0), Ok(()));
    }

    #[test]
    fn buy_check_accepts_at_the_boundary_within_the_tolerance() {
        // Short by 5e-10: inside the 1e-9 tolerance.
        assert_eq!(buy_check(100.0 - 5e-10, 0.0, 1.0, 100.0), Ok(()));
        assert_eq!(buy_check(0.0, 0.0, 0.0, 100.0), Ok(()));
    }

    #[test]
    fn buy_check_rejects_below_the_boundary_and_reports_required_and_available() {
        // Short by 2e-9: outside the tolerance.
        assert_eq!(
            buy_check(100.0 - 2e-9, 0.0, 1.0, 100.0),
            Err((100.0, 100.0 - 2e-9))
        );
        assert_eq!(
            buy_check(1_000.0, 900.0, 10.0, 20.0),
            Err((200.0, 100.0))
        );
    }

    #[test]
    fn buy_check_reports_a_clamped_available_when_reserved_exceeds_tokens() {
        assert_eq!(buy_check(10.0, 50.0, 1.0, 10.0), Err((10.0, 0.0)));
    }

    #[test]
    fn buy_check_ignores_a_non_positive_or_non_finite_notional() {
        assert_eq!(buy_check(0.0, 0.0, 0.0, 5.0), Ok(()));
        assert_eq!(buy_check(0.0, 0.0, 1.0, 0.0), Ok(()));
        assert_eq!(buy_check(0.0, 0.0, -1.0, 5.0), Ok(()));
        assert_eq!(buy_check(0.0, 0.0, f64::NAN, 5.0), Ok(()));
        assert_eq!(buy_check(0.0, 0.0, 1.0, f64::INFINITY), Ok(()));
    }

    #[test]
    fn sell_check_accepts_when_holdings_cover_the_order() {
        assert_eq!(sell_check(100.0, 0.0, 10.0), Ok(()));
        assert_eq!(sell_check(100.0, 90.0, 10.0), Ok(()));
        assert_eq!(sell_check(100.0 - 5e-10, 0.0, 100.0), Ok(()));
    }

    #[test]
    fn sell_check_rejects_below_the_boundary_and_reports_required_and_available() {
        assert_eq!(
            sell_check(100.0 - 2e-9, 0.0, 100.0),
            Err((100.0, 100.0 - 2e-9))
        );
        assert_eq!(sell_check(100.0, 50.0, 80.0), Err((80.0, 50.0)));
    }

    #[test]
    fn sell_check_clamps_a_negative_available_quantity_to_zero() {
        assert_eq!(sell_check(10.0, 50.0, 1.0), Err((1.0, 0.0)));
    }
}
