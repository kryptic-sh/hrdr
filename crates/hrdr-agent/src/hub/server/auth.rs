use super::config::HubHttpAuth;

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(super) fn is_http_authorized(
    auth: &HubHttpAuth,
    authorization_header: Option<&str>,
    tailscale_user_login: Option<&str>,
) -> bool {
    match auth {
        HubHttpAuth::Bearer(expected) => {
            if expected.trim().is_empty() {
                return false;
            }
            let Some(value) = authorization_header else {
                return false;
            };
            let Some((scheme, provided)) = value.trim().split_once(' ') else {
                return false;
            };
            if !scheme.eq_ignore_ascii_case("bearer") {
                return false;
            }
            let provided = provided.trim();
            !provided.is_empty() && constant_time_eq(provided.as_bytes(), expected.as_bytes())
        }
        HubHttpAuth::Tailscale { allowed_user } => {
            if allowed_user.trim().is_empty() {
                return false;
            }
            let Some(login) = tailscale_user_login
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return false;
            };
            constant_time_eq(login.as_bytes(), allowed_user.as_bytes())
        }
        HubHttpAuth::TailscaleAnyUser => tailscale_user_login
            .map(str::trim)
            .is_some_and(|s| !s.is_empty()),
    }
}
