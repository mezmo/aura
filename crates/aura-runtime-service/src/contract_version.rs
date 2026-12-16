//! The contract version a client was generated from, read from its request.

pub(crate) use aura_runtime_proto::contract_version::ContractVersion;
use aura_runtime_proto::{CONTRACT_VERSION, CONTRACT_VERSION_HEADER};
use http::HeaderMap;

use crate::refusal::Refusal;

/// The version the request's `x-aura-contract-version` header names. A
/// request without the header is taken as the current version, so a client
/// that does not send it reads every kind this server sends. A value that is
/// not a whole number from 1 to the server's own version is refused, since
/// the server cannot answer a contract newer than its own.
pub(crate) fn from_headers(headers: &HeaderMap) -> Result<ContractVersion, Refusal> {
    let Some(value) = headers.get(CONTRACT_VERSION_HEADER) else {
        return Ok(ContractVersion::CURRENT);
    };
    let version = value
        .to_str()
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .ok_or_else(|| {
            Refusal::invalid_request(format!(
                "`{CONTRACT_VERSION_HEADER}` must be a contract version number"
            ))
        })?;
    ContractVersion::new(version).ok_or_else(|| {
        Refusal::invalid_request(format!(
            "`{CONTRACT_VERSION_HEADER}` names contract version {version}; this server \
             answers versions 1 to {CONTRACT_VERSION}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;
    use crate::refusal::RefusalWord;

    fn headers_with(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTRACT_VERSION_HEADER,
            HeaderValue::from_str(value).expect("a header value"),
        );
        headers
    }

    #[test]
    fn no_header_is_the_current_version() {
        assert_eq!(
            from_headers(&HeaderMap::new()),
            Ok(ContractVersion::CURRENT)
        );
    }

    #[test]
    fn a_version_from_1_to_the_servers_own_is_taken() {
        assert_eq!(
            from_headers(&headers_with(&CONTRACT_VERSION.to_string())),
            Ok(ContractVersion::CURRENT)
        );
        assert_eq!(
            from_headers(&headers_with("1")),
            Ok(ContractVersion::new(1).expect("version 1"))
        );
    }

    #[test]
    fn zero_a_newer_version_and_text_are_invalid_requests() {
        let newer = (CONTRACT_VERSION + 1).to_string();
        for value in ["0", newer.as_str(), "one", "", "-1"] {
            let refusal = from_headers(&headers_with(value)).expect_err("a refusal");
            assert_eq!(refusal.word, RefusalWord::InvalidRequest, "{value:?}");
        }
    }
}
