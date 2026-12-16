//! The claim token a call presents in `x-aura-claim-token`.

use aura_events::claim::ClaimToken;
use aura_runtime_proto::CLAIM_TOKEN_HEADER;
use http::HeaderMap;

use crate::refusal::Refusal;

/// The claim token the call's metadata sends, read by
/// [`aura::claim_token_from_headers`] as the HTTP routes read it. No header
/// gives none. A malformed one is an invalid request.
pub(crate) fn sent_claim_token(headers: &HeaderMap) -> Result<Option<ClaimToken>, Refusal> {
    aura::claim_token_from_headers(headers).map_err(|malformed| {
        Refusal::invalid_request(format!("`{CLAIM_TOKEN_HEADER}`: {malformed}"))
    })
}

/// Refuses a call that sends any claim token, malformed or well-formed, as
/// an invalid request, as `GET /aura/runs/{id}/events` refuses one: reading
/// a run claims nothing.
pub(crate) fn no_claim_token_sent(headers: &HeaderMap) -> Result<(), Refusal> {
    match sent_claim_token(headers)? {
        None => Ok(()),
        Some(_) => Err(Refusal::invalid_request(format!(
            "`{CLAIM_TOKEN_HEADER}`: a run's events take no claim token"
        ))),
    }
}
