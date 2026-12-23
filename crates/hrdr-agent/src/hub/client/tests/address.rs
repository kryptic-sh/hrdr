//! Parsing and validating the hub address.

use super::*;

#[test]
fn hub_host_port_accepts_hosts_ipv4_bracketed_ipv6_and_ports() {
    let cases: [(&str, (&str, Option<u16>)); 12] = [
        ("hub.tailnet.ts.net", ("hub.tailnet.ts.net", None)),
        (
            "hub.tailnet.ts.net:9877",
            ("hub.tailnet.ts.net", Some(9877)),
        ),
        (
            "hub-1.tailnet.ts.net:9877",
            ("hub-1.tailnet.ts.net", Some(9877)),
        ),
        ("my_hub:9877", ("my_hub", Some(9877))),
        ("localhost:45850", ("localhost", Some(45850))),
        ("127.0.0.1:45850", ("127.0.0.1", Some(45850))),
        ("0.0.0.0:45850", ("0.0.0.0", Some(45850))),
        ("[fd7a::1]", ("[fd7a::1]", None)),
        ("[fd7a::1]:45850", ("[fd7a::1]", Some(45850))),
        ("[fd7a:0::1]:45850", ("[fd7a::1]", Some(45850))),
        ("example.com:1", ("example.com", Some(1))),
        ("example.com:65535", ("example.com", Some(65535))),
    ];
    for (raw, (host, port)) in cases {
        assert_eq!(
            parse_hub_host_port(raw),
            Ok((host.to_string(), port)),
            "{raw:?}"
        );
    }
}

#[test]
fn hub_host_port_rejects_malformed_targets_and_unbracketed_ipv6() {
    for raw in ["", " ", " hub:1", "hub:1 ", "hub :1", "hub:1\n", "hub\t:1"] {
        let err = parse_hub_host_port(raw).expect_err(raw);
        assert!(
            err.contains("empty") || err.contains("whitespace"),
            "{raw:?}: {err}"
        );
    }
    for (raw, expected) in [
        ("http://hub:9877", "scheme"),
        ("https://hub.tailnet.ts.net:9877", "scheme"),
        ("hub:9877/api", "path"),
        ("hub:9877?token=1", "path"),
        ("hub:9877#frag", "path"),
        ("user@hub:9877", "userinfo"),
        (":45850", "host"),
        ("hub:", "port"),
        ("[fd7a::1", "closing"),
        ("[]:1", "IPv6"),
        ("[not-ipv6]:1", "IPv6"),
        ("[fd7a::1]junk", "bracketed"),
        ("hub]:1", "brackets"),
        ("hub\":9877", "invalid character"),
        ("a\\b:9877", "invalid character"),
        ("%2f:9877", "invalid character"),
        ("..:9877", "empty label"),
        ("-:9877", "hyphen"),
        ("a..b:9877", "empty label"),
        (".a:9877", "empty label"),
        ("a.:9877", "empty label"),
        ("-a:9877", "hyphen"),
        ("a-:9877", "hyphen"),
        ("999.999.999.999:9877", "IPv4"),
    ] {
        let err = parse_hub_host_port(raw).expect_err(raw);
        assert!(err.contains(expected), "{raw:?}: {err}");
    }
    for raw in ["hub\"", "a\\b", "%2f", "..", "-"] {
        let err = parse_hub_host_port(raw).expect_err(raw);
        assert!(!err.is_empty(), "{raw:?}: {err}");
    }
    let long_label = format!("{}:9877", "a".repeat(64));
    assert!(
        parse_hub_host_port(&long_label)
            .expect_err("label over 63 chars")
            .contains("longer than 63"),
        "{long_label}"
    );
    let long_host = format!(
        "{}.{}.{}.{}:1",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(62)
    );
    assert!(
        parse_hub_host_port(&long_host)
            .expect_err("host over 253 bytes")
            .contains("too long"),
        "{long_host}"
    );
    for raw in ["fd7a::1", "::1", "fd7a::1:45850"] {
        let err = parse_hub_host_port(raw).expect_err(raw);
        assert!(
            err.contains(r#"bracket IPv6 addresses, e.g. "[fd7a::1]:45850""#),
            "{raw:?}: {err}"
        );
    }
    for raw in ["hub:0", "hub:65536", "hub:999999"] {
        let err = parse_hub_host_port(raw).expect_err(raw);
        assert!(err.contains("range"), "{raw:?}: {err}");
    }
    for raw in ["hub:abc", "hub:12a", "hub:-1", "hub:+1", "hub:１２"] {
        let err = parse_hub_host_port(raw).expect_err(raw);
        assert!(err.contains("numeric"), "{raw:?}: {err}");
    }
}

#[test]
fn hub_node_addr_requires_a_port_and_returns_normalized_host_port() {
    let missing = r#"missing a port; expected "host:port" with port 1..=65535 (e.g. "hub.tailnet.ts.net:9877")"#;
    for raw in ["hub.tailnet.ts.net", "[fd7a::1]"] {
        assert_eq!(
            validate_hub_node_addr(raw),
            Err(missing.to_string()),
            "{raw:?}"
        );
    }
    assert_eq!(
        validate_hub_node_addr("hub.tailnet.ts.net:9877"),
        Ok("hub.tailnet.ts.net:9877".to_string())
    );
    assert_eq!(
        validate_hub_node_addr("my_hub:9877"),
        Ok("my_hub:9877".to_string())
    );
    assert_eq!(
        validate_hub_node_addr("[fd7a:0::1]:45850"),
        Ok("[fd7a::1]:45850".to_string())
    );
    assert!(
        validate_hub_node_addr("http://hub:9877")
            .expect_err("scheme must be rejected")
            .contains("scheme")
    );
    assert!(
        validate_hub_node_addr("hub:0")
            .expect_err("port 0 must be rejected")
            .contains("range")
    );
    assert!(
        validate_hub_node_addr("hub\":9877")
            .expect_err("host quote must be rejected")
            .contains("invalid character")
    );
}

#[test]
fn from_hub_config_validates_and_normalizes_hub_addr() {
    let hub_key = InstallKey::generate();
    let mut cfg = HubConfig {
        addr: Some("[fd7a:0::1]:45850".to_string()),
        public_key: Some(hub_key.public_key_b64()),
        noise_public_key: Some(hub_key.noise_keypair().public_key_b64()),
        fingerprint: None,
        auto_connect: false,
    };
    let resolved = HubClientConfig::from_hub_config(&cfg).expect("valid hub config");
    assert_eq!(resolved.addr, "[fd7a::1]:45850");

    for bad in [
        "hub.tailnet.ts.net",
        "http://hub:9877",
        "hub:0",
        "fd7a::1",
        "hub\":9877",
        "a\\b:9877",
        "..:9877",
    ] {
        cfg.addr = Some(bad.to_string());
        let err = HubClientConfig::from_hub_config(&cfg).expect_err(bad);
        assert!(
            err.starts_with(&format!("hub.addr = {bad:?} is invalid; ")),
            "{bad:?}: {err}"
        );
    }
    cfg.addr = Some("   ".to_string());
    assert_eq!(
        HubClientConfig::from_hub_config(&cfg),
        Err(
            "hub.addr = \"   \" is invalid; must not contain whitespace or control characters"
                .to_string()
        )
    );
    cfg.addr = Some(String::new());
    assert_eq!(
        HubClientConfig::from_hub_config(&cfg),
        Err("hub.addr = \"\" is invalid; must not be empty".to_string())
    );
    cfg.addr = None;
    assert_eq!(
        HubClientConfig::from_hub_config(&cfg),
        Err("hub.addr is not configured".to_string())
    );
}

#[test]
fn accepted_hub_hosts_yield_parseable_hub_toml() {
    #[derive(serde::Deserialize)]
    struct ConfigRoot {
        hub: HubConfig,
    }

    let hub_key = InstallKey::generate();
    let noise_public_key = hub_key.noise_keypair().public_key_b64();
    let fingerprint = hub_key.fingerprint();
    for host in [
        "hub.tailnet.ts.net",
        "hub-1.tailnet.ts.net",
        "my_hub",
        "localhost",
        "127.0.0.1",
        "[fd7a::1]",
    ] {
        let addr = validate_hub_node_addr(&format!("{host}:9877"))
            .unwrap_or_else(|err| panic!("{host}: {err}"));
        let block = format!(
            "[hub]\naddr = \"{addr}\"\npublic_key = \"{}\"\nnoise_public_key = \"{noise_public_key}\"\nfingerprint = \"{fingerprint}\"",
            hub_key.public_key_b64(),
        );
        let parsed: ConfigRoot =
            toml::from_str(&block).unwrap_or_else(|err| panic!("{host}: {block}: {err}"));
        assert_eq!(parsed.hub.addr.as_deref(), Some(addr.as_str()), "{host}");
        assert!(
            parsed.hub.validate().is_empty(),
            "{host}: {:?}",
            parsed.hub.validate()
        );
    }
}
