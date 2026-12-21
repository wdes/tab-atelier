// SPDX-License-Identifier: MPL-2.0

//! The Kiosk's rule for who may call it.
//!
//! One credential — the Kiosk's own token — and the same rule the Kiosk always
//! had: it may arrive in an `Authorization: Bearer` header or as `?token=`, the
//! comparison is constant-time, and no token configured means nobody gets in
//! (rather than everybody). The *shape* is `tab-atelier-api`'s; this is the rule.
//!
//! Browser links that open a terminal, share or document do not carry the
//! kiosk token at all: [`KioskDocAuth`] accepts a path-bound `?sig=` HMAC tag
//! minted from the kiosk's separate link secret instead, so a leaked link
//! cannot be replayed on another route or recover the token.

use rocket::Request;
use rocket::http::Status;
use rocket::request::{FromRequest, Outcome};

use tab_atelier_api::auth::{Authenticator, Presented};
use tab_atelier_api::refusal::Refusal;
use tab_atelier_api::tokens_match;

/// The Kiosk's authenticator: the token, or the absence of one.
#[derive(Debug, Clone)]
pub struct KioskAuth {
    /// The token the panes require, or `None` for a Kiosk that answers 401 to
    /// everyone.
    pub token: Option<String>,
    /// Secret signing path-bound kiosk document/outbox/share links; never the
    /// kiosk token.
    pub link_secret: Option<String>,
}

impl Authenticator for KioskAuth {
    /// The Kiosk records nothing about the caller: one operator token, no
    /// identity to stamp. A handler that needs no principal takes no `Actor`.
    type Principal = ();

    fn authenticate(&self, presented: &Presented<'_>) -> Result<(), Refusal> {
        let Some(expected) = self.token.as_deref() else {
            // Fail closed. A Kiosk with no token is one nobody configured,
            // which is not the same as one meant to stand open.
            return Err(Refusal::new(
                Status::Unauthorized,
                "this Kiosk has no token configured, so it answers no one",
            ));
        };
        match presented.any() {
            Some(provided) if tokens_match(provided, expected) => Ok(()),
            _ => Err(Refusal::new(
                Status::Unauthorized,
                "the Kiosk token is missing or wrong",
            )),
        }
    }
}

/// Guard for document/outbox/share GET routes.
///
/// Accepts the kiosk token in an `Authorization: Bearer` header (API clients)
/// or a path-bound link signature in `?sig=` (links opened by a browser). The
/// signature is checked against this exact method and path+query, so a link
/// cannot be replayed on another route. A `?token=` query token is deliberately
/// not accepted here: old links carrying the user token are broken.
pub struct KioskDocAuth;

#[rocket::async_trait]
impl<'r> FromRequest<'r> for KioskDocAuth {
    type Error = ();

    async fn from_request(req: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        use std::sync::Arc;
        let Some(auth) = req.rocket().state::<Arc<KioskAuth>>() else {
            return Outcome::Error((Status::InternalServerError, ()));
        };
        let header = req
            .headers()
            .get_one("authorization")
            .and_then(|h| h.strip_prefix("Bearer "));
        if let (Some(provided), Some(expected)) = (header, auth.token.as_deref())
            && tokens_match(provided, expected)
        {
            return Outcome::Success(Self);
        }
        let query = req.uri().query().map(|q| q.as_str());
        let sig = query.and_then(|q| {
            q.split('&')
                .find_map(|p| p.strip_prefix("sig=").map(ToString::to_string))
        });
        if let (Some(sig), Some(secret)) = (sig, auth.link_secret.as_deref())
            && !secret.is_empty()
        {
            let target = crate::links::unsigned_target(req.uri().path().as_str(), query);
            let expected = crate::links::kiosk_link_sig(secret, req.method().as_str(), &target);
            if !expected.is_empty() && tokens_match(&sig, &expected) {
                return Outcome::Success(Self);
            }
        }
        Outcome::Error((Status::Unauthorized, ()))
    }
}

#[cfg(test)]
mod tests {
    use super::KioskAuth;
    use rocket::http::Status;
    use tab_atelier_api::auth::{Authenticator, Presented};

    fn auth(token: Option<&str>) -> KioskAuth {
        KioskAuth {
            token: token.map(str::to_string),
            link_secret: Some("link-secret".to_owned()),
        }
    }

    #[test]
    fn the_right_token_in_any_form_opens_it() {
        let a = auth(Some("s3cret"));
        assert!(
            a.authenticate(&Presented {
                header: None,
                bearer: Some("s3cret"),
                query: None
            })
            .is_ok()
        );
        assert!(
            a.authenticate(&Presented {
                header: None,
                bearer: None,
                query: Some("s3cret")
            })
            .is_ok()
        );
        assert!(
            a.authenticate(&Presented {
                header: Some("s3cret"),
                bearer: None,
                query: None
            })
            .is_ok()
        );
    }

    #[test]
    fn a_wrong_or_absent_token_is_unauthorized() {
        let a = auth(Some("s3cret"));
        for p in [
            Presented {
                header: None,
                bearer: Some("wrong"),
                query: None,
            },
            Presented {
                header: None,
                bearer: None,
                query: Some("wrong"),
            },
            Presented::default(),
        ] {
            let r = a.authenticate(&p).unwrap_err();
            assert_eq!(r.status, Status::Unauthorized);
        }
    }

    #[test]
    fn no_token_configured_fails_closed() {
        // Not "everyone in" — a Kiosk nobody configured answers nobody.
        let a = auth(None);
        assert!(a.authenticate(&Presented::default()).is_err());
        assert!(
            a.authenticate(&Presented {
                header: None,
                bearer: Some("anything"),
                query: None
            })
            .is_err()
        );
    }
}
