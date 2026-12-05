#![no_main]

use afc_adapters::EndpointPolicy;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(url) = std::str::from_utf8(data) else {
        return;
    };

    let policies = [
        EndpointPolicy::openai_official(),
        EndpointPolicy::gemini_official(),
        EndpointPolicy::anthropic_official(),
        EndpointPolicy::localhost_only(),
        EndpointPolicy::https_hosts(["sandbox.example.com"]),
        EndpointPolicy::https_domain_suffixes(["example.com"]),
    ];

    for policy in &policies {
        if let Ok(parsed) = policy.validate(url) {
            // Security invariants on EVERY accepted URL:
            assert!(parsed.username().is_empty(), "accepted embedded username");
            assert!(parsed.password().is_none(), "accepted embedded password");
            assert!(parsed.query().is_none(), "accepted query string");
            assert!(parsed.fragment().is_none(), "accepted fragment");
            let scheme = parsed.scheme();
            assert!(
                scheme == "https" || scheme == "http",
                "accepted unexpected scheme: {scheme}"
            );
            if scheme == "http" {
                let host = parsed.host_str().unwrap_or("");
                assert!(
                    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1"),
                    "accepted non-loopback plaintext HTTP host: {host}"
                );
            }
        }
    }

    if let Ok(policy) = EndpointPolicy::explicit_https_or_localhost([url]) {
        let parsed = policy.validate(url).expect("self-built policy must accept source URL");
        assert!(parsed.query().is_none());
        assert!(parsed.fragment().is_none());
        assert!(parsed.username().is_empty());
        assert!(parsed.password().is_none());
    }
});
