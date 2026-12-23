//! Exercise the deployment CLI without invoking Stellar or touching network state.
#![cfg(unix)]

use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

const CONFIG: &str =
    "DEPLOYER_ACCOUNT=testing\nUSDC_ISSUER=fixture-issuer\nXLM_ASSET=fixture-xlm\n";
const OUTPUTS: [&str; 2] = [".deployed-addresses", ".env.deployed"];

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(".env"), CONFIG).unwrap();
    let stellar = dir.path().join("stellar");
    fs::write(&stellar, "#!/bin/sh\ntouch stellar-invoked\nexit 99\n").unwrap();
    fs::set_permissions(stellar, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn dry_run(dir: &Path, executable: &str, script: &str, args: &[&str]) -> Output {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts")
        .join(script);
    let original_path = env::var_os("PATH").unwrap_or_default();
    let path =
        env::join_paths(std::iter::once(dir.to_path_buf()).chain(env::split_paths(&original_path)))
            .unwrap();
    let mut command = Command::new(executable);
    if executable == "pwsh" {
        command.args(["-NoProfile", "-NonInteractive", "-File"]);
    }
    let output = command
        .arg(script)
        .args(args)
        .env("PATH", path)
        .env_remove("DEPLOYER_ADDRESS")
        .env_remove("AGENT_REGISTRY_CONTRACT")
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(!dir.join("stellar-invoked").exists());
    output
}

fn stdout(output: Output, success: bool) -> String {
    assert_eq!(
        output.status.success(),
        success,
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn invoke_steps(output: &str) -> Vec<String> {
    const MARKER: &str = "Would invoke on ";
    output
        .lines()
        .filter_map(|line| {
            let rest = line.split_once(MARKER)?.1;
            Some(rest.split_whitespace().next()?.to_string())
        })
        .collect()
}

fn powershell_available() -> bool {
    Command::new("pwsh")
        .args(["-NoProfile", "-Command", "exit 0"])
        .status()
        .is_ok_and(|status| status.success())
}

fn script_invoke_steps(script: &str) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts")
        .join(script);
    let source = fs::read_to_string(path).unwrap();
    source
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim_start();
            let rest = if let Some(rest) = trimmed.strip_prefix("Invoke-Init \"") {
                rest
            } else if let Some(rest) = trimmed.strip_prefix("invoke_init \"") {
                rest
            } else {
                return None;
            };
            Some(rest.split('"').next()?.to_string())
        })
        .collect()
}

#[test]
fn wiring_steps_match_between_shell_and_powershell_scripts() {
    let dir = fixture();
    let shell_plan = stdout(
        dry_run(dir.path(), "bash", "deploy.sh", &["--dry-run"]),
        true,
    );
    let shell_steps = invoke_steps(&shell_plan);
    assert!(shell_steps.contains(&"escrow_set_invoice".to_string()));
    assert!(shell_steps.contains(&"escrow_xlm_set_invoice".to_string()));

    let ps_steps = if powershell_available() {
        let ps_plan = stdout(
            dry_run(dir.path(), "pwsh", "deploy.ps1", &["-DryRun"]),
            true,
        );
        invoke_steps(&ps_plan)
    } else {
        script_invoke_steps("deploy.ps1")
            .into_iter()
            .filter(|step| step != "invoice_set_agent_registry")
            .collect()
    };
    assert_eq!(ps_steps, shell_steps);
    let usdc_pos = ps_steps
        .iter()
        .position(|s| s == "escrow_set_invoice")
        .unwrap();
    let xlm_pos = ps_steps
        .iter()
        .position(|s| s == "escrow_xlm_set_invoice")
        .unwrap();
    assert!(usdc_pos < xlm_pos);
    let invoice_escrow_pos = ps_steps
        .iter()
        .position(|s| s == "invoice_set_escrow")
        .unwrap();
    assert!(invoice_escrow_pos < usdc_pos);
}

#[test]
fn deploy_scripts_wiring_calls_stay_in_sync() {
    let shell_steps = script_invoke_steps("deploy.sh");
    let ps_steps = script_invoke_steps("deploy.ps1");
    assert_eq!(ps_steps, shell_steps);
}

#[test]
fn shell_prints_deployments_in_order_without_creating_files() {
    let dir = fixture();
    let plan = stdout(
        dry_run(dir.path(), "bash", "deploy.sh", &["--dry-run"]),
        true,
    );
    assert!(plan.contains("<address-for-testing>"));
    assert!(
        plan.find("Deploying registry_contract").unwrap()
            < plan.find("Deploying invoice_contract").unwrap()
    );
    for output in OUTPUTS {
        assert!(!dir.path().join(output).exists());
    }
}

#[test]
fn shell_rejects_invalid_contract_without_creating_files() {
    let dir = fixture();
    let plan = stdout(
        dry_run(
            dir.path(),
            "bash",
            "deploy.sh",
            &["--dry-run", "--only", "unknown"],
        ),
        false,
    );
    assert!(plan.contains("unknown contract key"));
    for output in OUTPUTS {
        assert!(!dir.path().join(output).exists());
    }
}

fn assert_fresh_preserves_files(executable: &str, script: &str, args: &[&str]) {
    let dir = fixture();
    for output in OUTPUTS {
        fs::write(dir.path().join(output), "registry=existing-address\n").unwrap();
    }
    for _ in 0..2 {
        let plan = stdout(dry_run(dir.path(), executable, script, args), true);
        assert!(plan.contains("<address-for-testing>"));
        assert!(!plan.contains("existing-address"));
        for output in OUTPUTS {
            assert_eq!(
                fs::read_to_string(dir.path().join(output)).unwrap(),
                "registry=existing-address\n"
            );
        }
    }
}

#[test]
fn shell_fresh_dry_run_can_repeat_without_rewriting_files() {
    assert_fresh_preserves_files("bash", "deploy.sh", &["--dry-run", "--fresh"]);
}

#[test]
fn powershell_fresh_dry_run_can_repeat_without_rewriting_files() {
    if Command::new("pwsh")
        .args(["-NoProfile", "-Command", "exit 0"])
        .status()
        .is_ok_and(|status| status.success())
    {
        assert_fresh_preserves_files("pwsh", "deploy.ps1", &["-DryRun", "-Fresh"]);
    } else {
        eprintln!("PowerShell unavailable; dry-run subprocess test skipped");
    }
}
