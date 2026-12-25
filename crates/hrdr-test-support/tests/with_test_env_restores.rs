//! What `with_test_env` leaves behind once it has returned. It can only be read
//! after the helper has let go of its lock, when a sibling test may swap the same
//! variables, so this binary holds this one test and must stay that way.

extern crate hrdr_test_support;

/// The sandbox's data and config roots survive a private swap: after
/// `with_test_env` each variable is the ctor's value again, not unset — unset
/// sends the next test's sessions or credentials to the fallback under the real
/// profile on Windows.
#[test]
fn with_test_env_hands_the_sandbox_roots_back() {
    let (sandboxed_data, sandboxed_config, _) = hrdr_test_support::user_state_dirs();
    assert_eq!(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        Some(sandboxed_data.as_os_str())
    );
    assert_eq!(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        Some(sandboxed_config.as_os_str())
    );
    hrdr_test_support::with_test_env(|tmp| {
        let data = tmp.path().join("data");
        let config = tmp.path().join("config");
        assert_eq!(
            std::env::var_os("XDG_DATA_HOME").as_deref(),
            Some(data.as_os_str())
        );
        assert_eq!(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            Some(config.as_os_str())
        );
        assert!(data.is_dir(), "the private data root exists");
        assert!(config.is_dir(), "the private config root exists");
    });
    assert_eq!(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        Some(sandboxed_data.as_os_str())
    );
    assert_eq!(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        Some(sandboxed_config.as_os_str())
    );

    // A panicking closure must not leave either variable pointing into a
    // finished test's private root for every later test in the binary.
    let panicked = std::panic::catch_unwind(|| {
        hrdr_test_support::with_test_env(|tmp| {
            let data = tmp.path().join("data");
            let config = tmp.path().join("config");
            assert_eq!(
                std::env::var_os("XDG_DATA_HOME").as_deref(),
                Some(data.as_os_str())
            );
            assert_eq!(
                std::env::var_os("XDG_CONFIG_HOME").as_deref(),
                Some(config.as_os_str())
            );
            panic!("injected panic inside with_test_env");
        });
    });
    assert!(panicked.is_err());
    assert_eq!(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        Some(sandboxed_data.as_os_str())
    );
    assert_eq!(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        Some(sandboxed_config.as_os_str())
    );
}
