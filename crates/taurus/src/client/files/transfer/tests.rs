use super::*;
use serde_json::json;

#[test]
fn only_public_direct_http_sources_are_accepted() {
    for ip in [
        "127.0.0.1",
        "0.0.0.0",
        "10.1.1.1",
        "169.254.169.254",
        "100.64.1.1",
        "192.168.3.4",
        "198.18.0.1",
        "::1",
        "fc00::1",
        "fe80::1",
        "::ffff:127.0.0.1",
        "2002:7f00:1::",
        "2001:db8::1",
    ] {
        assert!(!public_address(ip.parse().unwrap()), "{ip}");
    }
    for ip in ["8.8.8.8", "2606:4700:4700::1111"] {
        assert!(public_address(ip.parse().unwrap()));
    }
    for url in [
        "not a url",
        "file:///tmp/a",
        "ftp://example.org/a",
        "https://user@example.org/a",
    ] {
        assert!(parse_public_url(url).is_err());
    }
}

#[test]
fn url_names_cannot_introduce_a_path_or_query() {
    assert_eq!(
        suggested_name(&parse_public_url("https://example.org/f/a%20b.pdf?x=3").unwrap()).unwrap(),
        "a b.pdf"
    );
    assert_eq!(
        suggested_name(&parse_public_url("https://example.org/").unwrap()).unwrap(),
        "download"
    );
    assert!(suggested_name(&parse_public_url("https://example.org/a%2Fb").unwrap()).is_err());
    assert_eq!(split_path("/A/B/a.pdf").unwrap(), ("/A/B", "a.pdf"));
    assert_eq!(split_path("a.pdf").unwrap(), ("", "a.pdf"));
    for input in ["/folder/", "a/..", r"a\b", ""] {
        assert!(split_path(input).is_err());
    }
}

#[test]
fn receipts_check_pending_id_and_convert_expiry_and_byte_size() {
    let mut raw = json!({"id":21,"file_name":"é.txt","byte_size":2,"content_type":"text/plain",
                         "checksum":"sha256:example","path":"/é.txt","expires_at":"2026-01-01T00:00:00Z"});
    let receipt = |v: &Json| serde_json::from_value::<Receipt>(v.clone()).unwrap();
    assert!(receipt(&raw).into_reference(22).is_err());
    let file = receipt(&raw).into_reference(21).unwrap();
    assert_eq!(
        file,
        json!({"id":21,"fileName":"é.txt","size":2,"checksum":"sha256:example",
                           "contentType":"text/plain","expiresAt":1767225600000_i64})
    );
    raw["expires_at"] = Json::Null;
    assert!(
        receipt(&raw)
            .into_reference(21)
            .unwrap()
            .get("expiresAt")
            .is_none()
    );
    raw["expires_at"] = json!(1800000000000_i64);
    assert_eq!(
        receipt(&raw).into_reference(21).unwrap()["expiresAt"],
        1800000000000_i64
    );
}

#[tokio::test]
async fn read_limit_is_enforced_without_a_content_length() {
    let response: Response =
        tonic::codegen::http::Response::new(Body::wrap_stream(futures_lite::stream::iter([
            Ok::<_, std::io::Error>("abc"),
            Ok("def"),
        ])))
        .into();
    assert!(response.content_length().is_none());
    assert!(bounded(response, 5, "Too large").await.is_err());
}
