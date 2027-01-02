# Four tests expect Unix paths and fail on Windows

2027-01-02

**Open:** the Windows CI job on `main` is red, first seen on `274e326`, which
changes only docs and so did not cause it; the runs before it were cancelled.
The `no test writes real user state` step fails with them, since it reruns the
suite.

- `hub_cli_resolves_state_dir_from_flag_env_config_and_default`,
  `hub_config_validate_accepts_server_only_settings_without_node_client_keys`
  and
  `hub_config_reads_server_keys_from_toml_and_refuses_unknown_and_secret_keys`
  use `/var/lib/hrdr-hub` as a state dir, which is not an absolute path on
  Windows and is refused.
- `a_second_process_lists_and_loads_a_saved_session_replaying_history` compares
  the listed `cwd`, sent as `C:/...`, with the native `\\?\C:\...` path.

**What it takes:** give the first three an absolute path of the platform, and
compare the last with `hrdr_tools::wire_path`. Nothing suggests a fault outside
the tests.
