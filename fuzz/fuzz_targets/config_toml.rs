#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };

    hrdr_agent::fuzz::fuzz_config_toml(s);
    hrdr_agent::fuzz::fuzz_config_env_scalars(s);
});
