use {
    dev_env_cli::{BackendTransport, Cli, CliCommand, CliError, ParseError},
    dev_env_loader::LoaderError,
    dev_env_model::ModelError,
    serde_json::{from_slice, Value as JsonValue},
    std::{
        env::temp_dir,
        error::Error,
        ffi::OsString,
        fs,
        io::ErrorKind,
        path::{Path, PathBuf},
        process::{Command, Output},
        sync::Mutex,
        time::{SystemTime, UNIX_EPOCH},
    },
};

#[cfg(unix)]
use libc::geteuid;

static BACKEND_LIFECYCLE_TEST_LOCK: Mutex<()> = Mutex::new(());

fn backend_endpoint_occupied() -> bool {
    match BackendTransport::bind() {
        Ok(listener) => {
            drop(listener);
            false
        }
        Err(error) if error.kind() == ErrorKind::AddrInUse => true,
        Err(error) => panic!("could not probe backend abstract endpoint: {error}"),
    }
}

struct Fixture {
    root: PathBuf,
    profiles: PathBuf,
    default_profile: PathBuf,
    trust_file: PathBuf,
}

impl Fixture {
    fn test_path() -> String {
        let mut entries = Vec::new();
        if Path::new("/run/current-system/sw/bin").is_dir() {
            entries.push("/run/current-system/sw/bin");
        }
        entries.push("/usr/bin:/bin");
        entries.join(":")
    }

    fn new() -> Self {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = temp_dir().join(format!("dev-env-cli-test-{}-{suffix}", std::process::id()));
        let profiles = root.join("profiles");
        fs::create_dir_all(&profiles).unwrap();
        let default_profile = root.join("default-profile");
        fs::write(&default_profile, "base\n").unwrap();
        let trust_file = root.join("trusted-hashes");
        let profile = format!(
            r#"schema = 1
id = "base"

[policy]
workspace_can_override = ["environment.variables.*"]
cli_can_override = ["environment.variables.*"]

[config.workspace]
root = "{}"
search = "fixed"

[config.shell]
default = "sh"

[config.shells.sh]
command = "/bin/sh"
kind = "posix"
command_arg = "-c"

[config.environment]
inherit_process = false

[config.environment.variables]
BASE = "base"
"#,
            root.display()
        );
        fs::write(profiles.join("00-base.toml"), profile).unwrap();
        Self {
            root,
            profiles,
            default_profile,
            trust_file,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dev-env"));
        command
            .env_clear()
            .env("PATH", Self::test_path())
            .env("HOME", self.root.join("home"))
            .env("DEVENV_PROFILES_DIR", &self.profiles)
            .env("DEVENV_DEFAULT_PROFILE_FILE", &self.default_profile)
            .env("DEVENV_TRUST_FILE", &self.trust_file)
            .current_dir(&self.root);
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run(fixture: &Fixture, arguments: &[&str]) -> Output {
    fixture
        .command()
        .arg("--offline")
        .args(arguments)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn parser_keeps_command_argv_and_supports_login_launcher() {
    let cli = Cli::parse_strings([
        "dev-env",
        "--profile",
        "base",
        "exec",
        "--",
        "printf",
        "%s",
        "argument with spaces",
    ])
    .unwrap();
    assert_eq!(cli.options().profile.as_deref(), Some("base"));
    assert!(matches!(
        cli.command(),
        CliCommand::Exec { ref command }
            if command == &[
                OsString::from("printf"),
                OsString::from("%s"),
                OsString::from("argument with spaces")
            ]
    ));

    let login = Cli::parse_strings(["/usr/bin/dev-env-login-shell", "-c", "printf ok"]).unwrap();
    assert!(matches!(login.command(), CliCommand::LoginShell { args } if args.len() == 2));

    assert!(matches!(
        Cli::parse_strings(["/bin/bash", "-c", "printf ok"]),
        Err(ParseError::UnknownOption { option }) if option == "-c"
    ));
}

#[test]
fn parser_rejects_malformed_cli_values_with_typed_errors() {
    assert!(matches!(
        Cli::parse_strings(["dev-env", "print", "--format", "xml"]),
        Err(ParseError::InvalidFormat { value }) if value == "xml"
    ));
    assert!(matches!(
        Cli::parse_strings(["dev-env", "--set", "not-an-assignment", "print"]),
        Err(ParseError::InvalidAssignment { option, .. }) if option == "--set"
    ));
    assert!(matches!(
        Cli::parse_strings(["dev-env", "shim", "--shell", "sh"]),
        Err(ParseError::MissingRequiredOption { option, .. }) if option == "--real"
    ));
    assert!(matches!(
        Cli::parse_strings(["dev-env", "backend", "status", "--socket", "/tmp/backend.sock"]),
        Err(ParseError::UnexpectedArgument { argument, .. }) if argument == "--socket"
    ));
    let wait_ready = Cli::parse_strings([
        "dev-env",
        "backend",
        "wait-ready",
        "--startup-timeout",
        "90000",
    ])
    .unwrap();
    assert_eq!(wait_ready.options().startup_timeout_ms, Some(90_000));
    assert!(matches!(
        Cli::parse_strings(["dev-env", "--startup-timeout", "0", "exec", "true"]),
        Err(ParseError::InvalidStartupTimeout { .. })
    ));
}

#[test]
fn print_exec_shell_login_and_shim_share_the_same_environment() {
    let fixture = Fixture::new();

    let printed = run(&fixture, &["print", "--json"]);
    assert!(
        printed.status.success(),
        "{}",
        String::from_utf8_lossy(&printed.stderr)
    );
    assert_eq!(stdout(&printed), "{\"BASE\":\"base\"}\n");

    let executed = run(&fixture, &["exec", "--", "/usr/bin/env"]);
    assert!(
        executed.status.success(),
        "{}",
        String::from_utf8_lossy(&executed.stderr)
    );
    assert_eq!(stdout(&executed), "BASE=base\n");

    let shell = run(
        &fixture,
        &[
            "shell",
            "--shell",
            "sh",
            "--",
            "-c",
            "printf '%s' \"$BASE\"",
        ],
    );
    assert!(
        shell.status.success(),
        "{}",
        String::from_utf8_lossy(&shell.stderr)
    );
    assert_eq!(stdout(&shell), "base");

    let login = run(
        &fixture,
        &["login-shell", "--", "-c", "printf '%s' \"$BASE\""],
    );
    assert!(
        login.status.success(),
        "{}",
        String::from_utf8_lossy(&login.stderr)
    );
    assert_eq!(stdout(&login), "base");

    let shim = run(
        &fixture,
        &[
            "shim",
            "--shell",
            "sh",
            "--real",
            "/bin/sh",
            "--",
            "-c",
            "printf '%s' \"$BASE\"",
        ],
    );
    assert!(
        shim.status.success(),
        "{}",
        String::from_utf8_lossy(&shim.stderr)
    );
    assert_eq!(stdout(&shim), "base");
}

#[test]
fn client_reports_startup_timeout_when_backend_is_unavailable() {
    let _backend_lifecycle = BACKEND_LIFECYCLE_TEST_LOCK
        .lock()
        .expect("backend lifecycle test lock poisoned");
    if backend_endpoint_occupied() {
        eprintln!(
            "skipping unavailable-backend test because a runtime instance owns the fixed endpoint"
        );
        return;
    }
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .env("DEVENV_STARTUP_TIMEOUT_MS", "1")
        .arg("print")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(74), "{stderr}");
    assert!(
        stderr.contains("DEVENV-E-BACKEND-STARTUP-TIMEOUT"),
        "{stderr}"
    );
    assert!(stderr.contains("last_state=unavailable"), "{stderr}");
    assert!(
        stderr.contains("startup_phase=endpoint_not_available"),
        "{stderr}"
    );
    assert!(stderr.contains("waited_ms="), "{stderr}");
    assert!(output.stdout.is_empty());
}

#[test]
fn backend_startup_failure_is_not_reported_as_success() {
    let _backend_lifecycle = BACKEND_LIFECYCLE_TEST_LOCK
        .lock()
        .expect("backend lifecycle test lock poisoned");
    if backend_endpoint_occupied() {
        eprintln!(
            "skipping backend startup test because a runtime instance owns the fixed endpoint"
        );
        return;
    }
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .env(
            "CONTAINER_INIT_BACKEND_ENDPOINT",
            fixture
                .root
                .join("missing-identity-broker")
                .to_string_lossy()
                .into_owned(),
        )
        .env("CONTAINER_INIT_BACKEND_PEER_UID", "0")
        .args(["backend", "run", "--initial-exec", "--", "/bin/true"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(74));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("identity broker unavailable"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn cli_runs_a_declared_provider_and_includes_its_shellenv_delta() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let provider = fixture.root.join("fake-provider");
    fs::write(
        &provider,
        "#!/bin/sh\nprintf '%s' '{\"PROVIDED\":\"from-provider\"}'\n",
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o755)).unwrap();
    let profile_path = fixture.profiles.join("00-base.toml");
    let mut profile = fs::read_to_string(&profile_path).unwrap();
    profile.push_str(&format!(
        r#"
[config.providers.fake]
executable = "{}"
shellenv = {{ argv = ["env"], format = "json", failure = "error" }}
"#,
        provider.display()
    ));
    fs::write(profile_path, profile).unwrap();

    let output = run(&fixture, &["print", "--format", "json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        stdout(&output),
        "{\"BASE\":\"base\",\"PROVIDED\":\"from-provider\"}\n"
    );
}

#[test]
fn declared_runtime_inputs_are_typed_before_the_environment_is_materialized() {
    let fixture = Fixture::new();
    let profile_path = fixture.profiles.join("00-base.toml");
    let mut profile = fs::read_to_string(&profile_path).unwrap();
    profile.push_str(
        r#"
[config.features.sample_tool]
auto_init = "never"

[inputs.SAMPLE_TOOL_AUTO_INIT]
target = "features.sample_tool.auto_init"
type = "enum"
values = ["never", "if-missing", "ask"]
aliases = { "1" = "if-missing" }
runtime = true
"#,
    );
    fs::write(profile_path, profile).unwrap();
    let mut command = fixture.command();
    command.arg("--offline");
    command.env("SAMPLE_TOOL_AUTO_INIT", "1");
    command.args(["explain", "--json", "features.sample_tool.auto_init"]);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: JsonValue = from_slice(&output.stdout).unwrap();
    assert_eq!(value["value"], "if-missing");
    assert_eq!(
        value["provenance"]["features.sample_tool.auto_init"]["origins"][1]["source"]["kind"],
        "environment"
    );
}

#[test]
fn cli_and_workspace_overlays_are_applied_after_the_profile() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.join(".dev-env.toml"),
        r#"schema = 1
id = "workspace"

[override."environment.variables.BASE"]
op = "set"
value = "workspace"
reason = "workspace policy"
"#,
    )
    .unwrap();
    let workspace = run(&fixture, &["print", "--format", "json"]);
    assert!(
        workspace.status.success(),
        "{}",
        String::from_utf8_lossy(&workspace.stderr)
    );
    assert_eq!(stdout(&workspace), "{\"BASE\":\"workspace\"}\n");

    let cli = run(
        &fixture,
        &[
            "print",
            "--format",
            "json",
            "--set",
            "environment.variables.BASE=cli",
        ],
    );
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    assert_eq!(stdout(&cli), "{\"BASE\":\"cli\"}\n");
}

#[test]
fn bare_workspace_overlay_headers_are_optional_and_ambiguous_files_need_config() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.join(".dev-env.local.toml"),
        r#"[override."environment.variables.BASE"]
op = "set"
value = "bare-overlay"
reason = "local workspace choice"
"#,
    )
    .unwrap();
    let local = run(&fixture, &["print", "--format", "json"]);
    assert!(
        local.status.success(),
        "{}",
        String::from_utf8_lossy(&local.stderr)
    );
    assert_eq!(stdout(&local), "{\"BASE\":\"bare-overlay\"}\n");
    fs::remove_file(fixture.root.join(".dev-env.local.toml")).unwrap();

    fs::create_dir_all(fixture.root.join(".dev-env")).unwrap();
    fs::write(
        fixture.root.join(".dev-env.toml"),
        r#"[override."environment.variables.BASE"]
op = "set"
value = "conventional"
reason = "conventional workspace choice"
"#,
    )
    .unwrap();
    fs::write(
        fixture.root.join(".dev-env/config.toml"),
        r#"[override."environment.variables.BASE"]
op = "set"
value = "directory"
reason = "directory workspace choice"
"#,
    )
    .unwrap();
    let ambiguous = run(&fixture, &["print", "--format", "json"]);
    assert!(!ambiguous.status.success());
    assert!(String::from_utf8_lossy(&ambiguous.stderr).contains("use --config"));

    let selected = run(
        &fixture,
        &[
            "print",
            "--format",
            "json",
            "--config",
            ".dev-env/config.toml",
        ],
    );
    assert!(
        selected.status.success(),
        "{}",
        String::from_utf8_lossy(&selected.stderr)
    );
    assert_eq!(stdout(&selected), "{\"BASE\":\"directory\"}\n");
}

#[test]
fn explain_and_doctor_are_auditable_without_running_a_provider() {
    let fixture = Fixture::new();
    let explained = run(
        &fixture,
        &["explain", "--json", "environment.variables.BASE"],
    );
    assert!(
        explained.status.success(),
        "{}",
        String::from_utf8_lossy(&explained.stderr)
    );
    let value: JsonValue = from_slice(&explained.stdout).unwrap();
    assert_eq!(value["value"], "base");
    assert_eq!(value["merge_policy"], "strict");
    assert_eq!(
        value["provenance"]["environment.variables.BASE"]["sensitivity"],
        "public"
    );

    let doctor = run(&fixture, &["doctor", "--json"]);
    assert!(
        doctor.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let report: JsonValue = from_slice(&doctor.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert!(report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|check| check["name"] == "shell.sh"));
}

#[test]
fn trust_records_a_hash_without_storing_the_file_contents() {
    let fixture = Fixture::new();
    let profile = fixture.profiles.join("00-base.toml");
    let trusted = run(&fixture, &["trust", profile.to_str().unwrap()]);
    assert!(
        trusted.status.success(),
        "{}",
        String::from_utf8_lossy(&trusted.stderr)
    );
    let trusted_text = stdout(&trusted);
    let hash = trusted_text.strip_prefix("trusted: ").unwrap().trim();
    assert_eq!(hash.len(), 64);
    let store = fs::read_to_string(&fixture.trust_file).unwrap();
    assert_eq!(store.trim(), hash);
    assert!(!store.contains("schema = 1"));
}

#[test]
fn child_exit_status_is_not_wrapped_by_the_cli() {
    let fixture = Fixture::new();
    let output = run(&fixture, &["exec", "--", "/bin/sh", "-c", "exit 23"]);
    assert_eq!(output.status.code(), Some(23));
}

#[test]
fn cli_error_keeps_a_structured_loader_error_as_its_source() {
    let error = CliError::Loader(LoaderError::Model {
        location: Some("fixture.toml".to_owned()),
        source: ModelError::MissingDefaultShell {
            shell: "missing".to_owned(),
        },
    });
    let source = Error::source(&error).unwrap();
    assert!(source.downcast_ref::<LoaderError>().is_some());
    assert!(source
        .source()
        .unwrap()
        .downcast_ref::<ModelError>()
        .is_some());
}

#[cfg(unix)]
#[test]
fn root_explicit_shim_rebootstraps_with_original_argv_and_runtime_inputs() {
    use std::os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    };

    if unsafe { geteuid() } != 0 {
        return;
    }

    let fixture = Fixture::new();
    let container_init = fixture.root.join("fake-container-init");
    let real_shell = fixture.root.join("real-bash");
    let argv_file = fixture.root.join("bootstrap-argv");
    let environment_file = fixture.root.join("bootstrap-environment");
    fs::write(
        &container_init,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s\\n' \"${{HOST_UID-unset}}\" \"${{HOST_GID-unset}}\" \"${{CONTAINER_HOME-unset}}\" \"${{RUN_AS_ROOT-unset}}\" > '{}'\n",
            argv_file.display(),
            environment_file.display(),
        ),
    )
    .unwrap();
    fs::write(&real_shell, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&container_init, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&real_shell, fs::Permissions::from_mode(0o755)).unwrap();

    let mut command = fixture.command();
    command
        .arg0("dev-env")
        .env("DEVENV_CONTAINER_INIT", &container_init)
        .env("DEVENV_BOOTSTRAP_REAL_SHELL", &real_shell)
        .env("HOST_UID", "1001:1002")
        .env("HOST_GID", "1002")
        .env("CONTAINER_HOME", "/home/user")
        .env("RUN_AS_ROOT", "0")
        .args([
            "shim",
            "--shell",
            "bash",
            "--real",
            real_shell.to_str().unwrap(),
            "--",
            "-l",
            "-c",
            "printf '%s' \"argument\"",
            "literal;$(not-a-command)",
        ]);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    assert_eq!(
        fs::read_to_string(&argv_file).unwrap(),
        format!(
            "exec\n--\n{}\n-l\n-c\nprintf '%s' \"argument\"\nliteral;$(not-a-command)\n",
            real_shell.display()
        )
    );
    assert_eq!(
        fs::read_to_string(&environment_file).unwrap(),
        "1001:1002\n1002\n/home/user\n0\n"
    );
    assert_eq!(fs::metadata(&container_init).unwrap().mode() & 0o111, 0o111);
}

#[cfg(unix)]
struct InvalidBootstrapCase {
    container_init: Option<&'static str>,
    real_shell: Option<PathBuf>,
    expected: &'static str,
}

#[cfg(unix)]
#[test]
fn root_explicit_shim_reports_invalid_bootstrap_configuration() {
    use std::os::unix::process::CommandExt;

    if unsafe { geteuid() } != 0 {
        return;
    }

    let fixture = Fixture::new();
    let cases = [
        InvalidBootstrapCase {
            container_init: Some("relative/container-init"),
            real_shell: Some(PathBuf::from("/bin/sh")),
            expected: "must be absolute",
        },
        InvalidBootstrapCase {
            container_init: Some("/bin/sh"),
            real_shell: None,
            expected: "DEVENV_BOOTSTRAP_REAL_SHELL",
        },
    ];

    for case in cases {
        let mut command = fixture.command();
        command.arg0("dev-env");
        command.args([
            "shim", "--shell", "bash", "--real", "/bin/sh", "--", "-c", "true",
        ]);
        if let Some(container_init) = case.container_init {
            command.env("DEVENV_CONTAINER_INIT", container_init);
        }
        if let Some(real_shell) = case.real_shell {
            command.env("DEVENV_BOOTSTRAP_REAL_SHELL", real_shell);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(65));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("DEVENV-E-BOOTSTRAP"), "{stderr}");
        assert!(stderr.contains(case.expected), "{stderr}");
    }
}
