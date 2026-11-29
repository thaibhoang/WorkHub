//! Two-step confirmation for tools with heavy or hard-to-undo effects. Without a
//! valid token such a tool does nothing and returns one; the token binds the tool,
//! its arguments and the target's current state, and expires after [`TTL_SECS`],
//! so it cannot be guessed, reused for other arguments, or used after the target
//! changed. Pure apart from the clock.

use sha2::{Digest, Sha256};
use serde_json::Value;

pub const TTL_SECS: u64 = 600;

#[derive(Clone)]
pub struct Confirmer {
    secret: [u8; 32],
}

impl Confirmer {
    /// `secret`: any string (hashed); shared with whoever else must issue or check
    /// tokens (the assistant's UI confirm button).
    pub fn new(secret: &str) -> Self {
        Self { secret: Sha256::digest(secret.as_bytes()).into() }
    }

    pub fn random() -> Self {
        Self { secret: rand::random() }
    }

    pub fn issue(&self, tool: &str, args: &Value, state: &str) -> String {
        self.issue_at(now(), tool, args, state)
    }

    pub fn check(&self, token: &str, tool: &str, args: &Value, state: &str) -> bool {
        self.check_at(now(), token, tool, args, state)
    }

    fn issue_at(&self, ts: u64, tool: &str, args: &Value, state: &str) -> String {
        format!("{ts}.{}", self.mac(ts, tool, args, state))
    }

    fn check_at(&self, now: u64, token: &str, tool: &str, args: &Value, state: &str) -> bool {
        let Some((ts, mac)) = token.trim().split_once('.') else { return false };
        let Ok(ts) = ts.parse::<u64>() else { return false };
        if ts > now + 5 || now - ts.min(now) > TTL_SECS {
            return false;
        }
        let want = self.mac(ts, tool, args, state);
        // Constant-time enough for a 128-bit tag compared once per call.
        want.len() == mac.len() && want.bytes().zip(mac.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
    }

    fn mac(&self, ts: u64, tool: &str, args: &Value, state: &str) -> String {
        let mut h = Sha256::new();
        h.update(self.secret);
        for part in [ts.to_string().as_str(), tool, &canonical(args), state] {
            h.update((part.len() as u64).to_be_bytes());
            h.update(part.as_bytes());
        }
        h.finalize()[..16].iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// Arguments without the token itself and without nulls (an omitted optional and an
/// explicit null mean the same). serde_json maps are sorted, so this is canonical.
fn canonical(args: &Value) -> String {
    let mut v = args.clone();
    if let Value::Object(m) = &mut v {
        m.remove("confirm_token");
        m.retain(|_, x| !x.is_null());
    }
    v.to_string()
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn token_binds_tool_args_state_and_time() {
        let c = Confirmer::new("s");
        let args = json!({"task": "abc", "reason": "dup"});
        let t = c.issue_at(1000, "cancel_task", &args, "v7");
        assert!(c.check_at(1000 + 60, &t, "cancel_task", &args, "v7"));
        // The token argument itself and nulls do not matter.
        let with_token = json!({"task": "abc", "reason": "dup", "confirm_token": t, "x": null});
        assert!(c.check_at(1001, &t, "cancel_task", &with_token, "v7"));
        assert!(!c.check_at(1001, &t, "resume_task", &args, "v7"), "other tool");
        assert!(!c.check_at(1001, &t, "cancel_task", &json!({"task": "abc", "reason": "x"}), "v7"), "other args");
        assert!(!c.check_at(1001, &t, "cancel_task", &args, "v8"), "state changed");
        assert!(!c.check_at(1000 + TTL_SECS + 1, &t, "cancel_task", &args, "v7"), "expired");
        assert!(!Confirmer::new("other").check_at(1001, &t, "cancel_task", &args, "v7"), "other secret");
        assert!(!c.check_at(1001, "garbage", "cancel_task", &args, "v7"));
        assert!(!c.check_at(1001, "1000.00", "cancel_task", &args, "v7"));
    }
}
