#![no_main]

use std::sync::OnceLock;

use hrdr_agent::{
    ModelRef,
    ModelSpec,
    ProviderName,
    catalog_provider_key,
};
use libfuzzer_sys::fuzz_target;

static BASE_MODEL_REF: OnceLock<ModelRef> = OnceLock::new();

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };

    let pn = ProviderName::new(s);
    assert_eq!(ProviderName::new(pn.as_str()), pn);
    let _ = catalog_provider_key(Some(s));

    if let Ok(mr) = s.parse::<ModelRef>() {
        assert!(!mr.provider().as_str().is_empty());
        assert!(!mr.model().is_empty());
        let rendered = mr.to_string();
        assert_eq!(rendered.parse::<ModelRef>(), Ok(mr.clone()));
        let json = serde_json::to_string(&mr).expect("ModelRef serializes");
        assert_eq!(
            serde_json::from_str::<ModelRef>(&json).expect("ModelRef deserializes"),
            mr
        );
    }

    if let Ok(ms) = s.parse::<ModelSpec>() {
        let rendered = ms.to_string();
        assert_eq!(rendered.parse::<ModelSpec>(), Ok(ms.clone()));
        let json = serde_json::to_string(&ms).expect("ModelSpec serializes");
        assert_eq!(
            serde_json::from_str::<ModelSpec>(&json).expect("ModelSpec deserializes"),
            ms
        );
        let base = BASE_MODEL_REF.get_or_init(|| "zen://kimi-k2".parse().expect("valid base ref"));
        let applied = ms.apply(base);
        assert_eq!(applied.is_none(), matches!(ms, ModelSpec::ProviderOnly(_)));
    }
});
