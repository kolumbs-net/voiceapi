//! Who may call what. voiceapi does not sign anyone in: it trusts access tokens
//! from one sign-in server (OAuth 2.1, checked offline with `auth::check`), and
//! the token's role decides which operations the caller may use.

use auth::check::{self, Verifier};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Reader,
    Admin,
}

/// The caller of one request or connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caller {
    Anonymous,
    User { email: String, role: Role },
}

impl Caller {
    pub fn role(&self) -> Option<Role> {
        match self {
            Caller::Anonymous => None,
            Caller::User { role, .. } => Some(*role),
        }
    }

    /// For the audit log.
    pub fn label(&self) -> String {
        match self {
            Caller::Anonymous => "anonymous".into(),
            Caller::User { email, .. } => email.clone(),
        }
    }
}

/// The role an operation needs; `None` means anyone, signed in or not.
pub fn required_role(op: &str) -> Option<Role> {
    match op {
        "health" => None,
        "list_sms" | "read_sms" => Some(Role::Reader),
        _ => Some(Role::Admin),
    }
}

pub fn allowed(op: &str, caller: &Caller) -> bool {
    match required_role(op) {
        None => true,
        Some(need) => caller.role().is_some_and(|r| r >= need),
    }
}

pub struct Auth {
    verifier: Option<Verifier>,
    /// The MCP endpoint's public URL: the tokens' audience.
    pub resource: String,
    /// Where the protected-resource metadata is served publicly.
    pub metadata_url: String,
    pub issuer: Option<String>,
}

impl Auth {
    /// `VOICEAPI_AUTH_ISSUER` names the sign-in server; without it only
    /// `health` answers. `VOICEAPI_PUBLIC_URL` is voiceapi's base URL as
    /// clients see it (behind the proxy), default `http://localhost:9500`.
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let base = var("VOICEAPI_PUBLIC_URL")
            .unwrap_or_else(|| "http://localhost:9500".into())
            .trim_end_matches('/')
            .to_string();
        let issuer = var("VOICEAPI_AUTH_ISSUER").map(|i| i.trim_end_matches('/').to_string());
        Self::new(&base, issuer, Verifier::fetching)
    }

    pub fn new(
        base: &str,
        issuer: Option<String>,
        make: impl FnOnce(&str, &str) -> Verifier,
    ) -> Self {
        let resource = format!("{base}/mcp");
        Self {
            verifier: issuer.as_deref().map(|i| make(i, &resource)),
            metadata_url: format!("{base}/.well-known/oauth-protected-resource"),
            resource,
            issuer,
        }
    }

    /// The caller behind an `Authorization` header value. No header is
    /// `Anonymous`; a bad token is an error, so the client learns to sign in again.
    pub fn caller(&self, authorization: Option<&str>) -> Result<Caller, String> {
        let Some(header) = authorization else {
            return Ok(Caller::Anonymous);
        };
        let token = check::bearer(header).ok_or("expected a Bearer token")?;
        let verifier = self
            .verifier
            .as_ref()
            .ok_or("sign-in is not configured on this server")?;
        let claims = verifier
            .verify(token, chrono::Utc::now().timestamp())
            .map_err(|e| e.to_string())?;
        let role = match claims.role.as_str() {
            "admin" => Role::Admin,
            "reader" => Role::Reader,
            other => return Err(format!("unknown role {other}")),
        };
        Ok(Caller::User { email: claims.email, role })
    }

    pub fn metadata(&self) -> Value {
        let issuer = self.issuer.as_deref().unwrap_or("");
        serde_json::from_str(&check::resource_metadata(&self.resource, issuer, "voiceapi"))
            .unwrap_or(Value::Null)
    }

    pub fn www_authenticate(&self, error: Option<&str>) -> String {
        check::www_authenticate(&self.metadata_url, error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(role: Role) -> Caller {
        Caller::User { email: "a@example.com".into(), role }
    }

    #[test]
    fn roles_gate_operations() {
        assert!(allowed("health", &Caller::Anonymous));
        assert!(!allowed("list_sms", &Caller::Anonymous));
        assert!(allowed("list_sms", &user(Role::Reader)));
        assert!(allowed("read_sms", &user(Role::Reader)));
        assert!(!allowed("delete_sms", &user(Role::Reader)));
        assert!(!allowed("set_config", &user(Role::Reader)));
        assert!(allowed("set_config", &user(Role::Admin)));
        assert!(!allowed("send_sms", &user(Role::Reader)));
        assert!(allowed("send_sms", &user(Role::Admin)));
        assert!(!allowed("anything_new", &user(Role::Reader)));
    }

    #[test]
    fn without_an_issuer_tokens_are_refused() {
        let a = Auth::new("http://localhost:9500", None, |_, _| unreachable!());
        assert_eq!(a.caller(None), Ok(Caller::Anonymous));
        assert!(a.caller(Some("Bearer x.y.z")).is_err());
        assert_eq!(a.resource, "http://localhost:9500/mcp");
        assert_eq!(
            a.metadata_url,
            "http://localhost:9500/.well-known/oauth-protected-resource"
        );
    }
}
