//! AWS EC2 inventory and SSM session integration.
//!
//! Inventory uses the AWS CLI (`aws ec2 describe-instances --output json`),
//! honouring the standard AWS credential/region chain. `DECKTERM_AWS_CLI`
//! overrides the `aws` executable (used by tests and custom wrappers).
//! SSM sessions launch through `aws ssm start-session` (requires the AWS CLI
//! and `session-manager-plugin` installed on this machine).

use serde_json::Value;

use crate::config::Profile;
use crate::settings::AppSettings;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ec2Instance {
    pub id: String,
    pub name: String,
    pub state: String,
    pub instance_type: String,
    pub public_ip: Option<String>,
    pub private_ip: Option<String>,
    pub availability_zone: Option<String>,
}

pub fn aws_cli() -> String {
    std::env::var("DECKTERM_AWS_CLI")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "aws".to_string())
}

pub fn describe_args(region: Option<&str>, aws_profile: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "ec2".to_string(),
        "describe-instances".to_string(),
        "--output".to_string(),
        "json".to_string(),
    ];
    if let Some(r) = region.filter(|r| !r.trim().is_empty()) {
        args.push("--region".into());
        args.push(r.trim().into());
    }
    if let Some(p) = aws_profile.filter(|p| !p.trim().is_empty()) {
        args.push("--profile".into());
        args.push(p.trim().into());
    }
    args
}

/// Parse `aws ec2 describe-instances --output json` output.
pub fn parse_instances(json: &str) -> Result<Vec<Ec2Instance>, String> {
    let root: Value = serde_json::from_str(json).map_err(|e| format!("invalid AWS JSON: {e}"))?;
    let reservations = root
        .get("Reservations")
        .and_then(Value::as_array)
        .ok_or_else(|| "AWS response has no Reservations array".to_string())?;
    let mut out = Vec::new();
    for res in reservations {
        let Some(instances) = res.get("Instances").and_then(Value::as_array) else {
            continue;
        };
        for inst in instances {
            let Some(id) = inst.get("InstanceId").and_then(Value::as_str) else {
                continue;
            };
            let state = inst
                .get("State")
                .and_then(|s| s.get("Name"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let name = inst
                .get("Tags")
                .and_then(Value::as_array)
                .and_then(|tags| {
                    tags.iter()
                        .find(|t| t.get("Key").and_then(Value::as_str) == Some("Name"))
                        .and_then(|t| t.get("Value").and_then(Value::as_str))
                })
                .unwrap_or("")
                .to_string();
            let s = |k: &str| {
                inst.get(k)
                    .and_then(Value::as_str)
                    .map(|x| x.to_string())
            };
            out.push(Ec2Instance {
                id: id.to_string(),
                name: if name.is_empty() {
                    id.to_string()
                } else {
                    name
                },
                state,
                instance_type: s("InstanceType").unwrap_or_default(),
                public_ip: s("PublicIpAddress"),
                private_ip: s("PrivateIpAddress"),
                availability_zone: inst
                    .get("Placement")
                    .and_then(|p| p.get("AvailabilityZone"))
                    .and_then(Value::as_str)
                    .map(|x| x.to_string()),
            });
        }
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(out)
}

/// Run the AWS CLI with an explicit executable (testable).
pub fn describe_instances_with_cli(
    cli: &str,
    region: Option<&str>,
    aws_profile: Option<&str>,
) -> Result<Vec<Ec2Instance>, String> {
    let out = std::process::Command::new(cli)
        .args(describe_args(region, aws_profile))
        .output()
        .map_err(|e| {
            format!(
                "cannot run AWS CLI '{cli}': {e}. Install AWS CLI v2 and configure credentials (aws configure / SSO), or set DECKTERM_AWS_CLI."
            )
        })?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("AWS CLI failed ({}): {}", out.status, err.trim()));
    }
    parse_instances(&String::from_utf8_lossy(&out.stdout))
}

pub fn describe_instances(
    region: Option<&str>,
    aws_profile: Option<&str>,
) -> Result<Vec<Ec2Instance>, String> {
    describe_instances_with_cli(&aws_cli(), region, aws_profile)
}

/// Build a deckterm SSH profile for an instance (prefers public IP; users
/// without a public IP can use SSM below).
pub fn ssh_profile(inst: &Ec2Instance, user: &str) -> Result<Profile, String> {
    let host = inst
        .public_ip
        .clone()
        .or_else(|| inst.private_ip.clone())
        .ok_or_else(|| format!("instance {} has no public or private IP", inst.id))?;
    Ok(Profile {
        name: format!("ec2-{}", inst.id),
        host,
        user: if user.trim().is_empty() {
            "ubuntu".into()
        } else {
            user.trim().to_string()
        },
        port: 22,
        key: None,
        password: None,
        command: None,
        shell: None,
        local: false,
        env: Default::default(),
    })
}

/// Shell command line that opens an interactive SSM session for `instance_id`.
pub fn ssm_shell_command(instance_id: &str, region: Option<&str>, aws_profile: Option<&str>) -> String {
    let mut cmd = format!("aws ssm start-session --target {}", shell_quote(instance_id.trim()));
    if let Some(r) = region.filter(|r| !r.trim().is_empty()) {
        cmd.push_str(" --region ");
        cmd.push_str(&shell_quote(r.trim()));
    }
    if let Some(p) = aws_profile.filter(|p| !p.trim().is_empty()) {
        cmd.push_str(" --profile ");
        cmd.push_str(&shell_quote(p.trim()));
    }
    cmd
}

fn shell_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:@".contains(c))
    {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('"', "\\\""))
    }
}

/// Build a local deckterm profile that runs an SSM interactive session.
pub fn ssm_profile(
    inst: &Ec2Instance,
    region: Option<&str>,
    aws_profile: Option<&str>,
) -> Profile {
    Profile {
        name: format!("ssm-{}", inst.id),
        host: "local".into(),
        user: "local".into(),
        port: 22,
        key: None,
        password: None,
        command: None,
        shell: Some(ssm_shell_command(&inst.id, region, aws_profile)),
        local: true,
        env: Default::default(),
    }
}

/// True when the AWS CLI binary exists on PATH (for UI hints).
pub fn cli_available() -> bool {
    std::process::Command::new(aws_cli())
        .arg("--version")
        .output()
        .is_ok()
}

/// Environment variables from settings are not used by AWS CLI calls here;
/// AWS CLI reads its own credential chain. Kept so settings/env can extend in
/// one place if needed.
pub fn apply_env(_settings: &AppSettings) {}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
      "Reservations": [
        {"Instances": [
          {"InstanceId": "i-0abc", "InstanceType": "t3.micro",
           "State": {"Name": "running"}, "PublicIpAddress": "3.1.2.3",
           "PrivateIpAddress": "10.0.0.5",
           "Placement": {"AvailabilityZone": "ap-southeast-1a"},
           "Tags": [{"Key": "Name", "Value": "web-1"}]}
        ]},
        {"Instances": [
          {"InstanceId": "i-0def", "InstanceType": "c6i.large",
           "State": {"Name": "stopped"}, "PrivateIpAddress": "10.0.0.9",
           "Tags": []}
        ]}
      ]
    }"#;

    #[test]
    fn parses_inventory_fixture() {
        let instances = parse_instances(FIXTURE).unwrap();
        assert_eq!(instances.len(), 2);
        // sorted by name: i-0def before web-1? "i-..." < "web-1"
        assert_eq!(instances[0].id, "i-0def");
        assert_eq!(instances[0].name, "i-0def");
        assert_eq!(instances[0].state, "stopped");
        let web = instances.iter().find(|i| i.name == "web-1").unwrap();
        assert_eq!(web.public_ip.as_deref(), Some("3.1.2.3"));
        assert_eq!(web.availability_zone.as_deref(), Some("ap-southeast-1a"));
        assert_eq!(web.instance_type, "t3.micro");
    }

    #[test]
    fn builds_ssh_and_ssm_profiles() {
        let inst = parse_instances(FIXTURE).unwrap().remove(0);
        let dir = std::env::temp_dir();
        // Use the stopped/no-public instance explicitly.
        let instances = parse_instances(FIXTURE).unwrap();
        let no_ip = instances.iter().find(|i| i.id == "i-0def").unwrap();
        let ssh = ssh_profile(no_ip, "ubuntu").unwrap();
        assert_eq!(ssh.host, "10.0.0.9");
        let ssm = ssm_profile(no_ip, Some("ap-southeast-1"), Some("dev"));
        assert!(ssm.local);
        assert_eq!(
            ssm.shell.as_deref(),
            Some("aws ssm start-session --target i-0def --region ap-southeast-1 --profile dev")
        );
        assert!(!ssm_shell_command("i-1", None, None).contains("--region"));
        let _ = (inst, dir);
    }

    #[test]
    fn describe_args_include_region_and_profile() {
        let args = describe_args(Some("us-east-1"), Some("work"));
        assert_eq!(args[0], "ec2");
        assert!(args.windows(2).any(|w| w == ["--region", "us-east-1"]));
        assert!(args.windows(2).any(|w| w == ["--profile", "work"]));
    }

    #[cfg(windows)]
    #[test]
    fn invokes_configured_aws_cli_and_parses_output() {
        let path = std::env::temp_dir().join(format!(
            "deckterm-fake-aws-{}.cmd",
            std::process::id()
        ));
        // echo with no shell metacharacters except quotes/braces/commas.
        std::fs::write(
            &path,
            "@echo off\r\necho {\"Reservations\":[{\"Instances\":[{\"InstanceId\":\"i-123\",\"InstanceType\":\"t3.small\",\"State\":{\"Name\":\"running\"},\"PublicIpAddress\":\"1.2.3.4\",\"PrivateIpAddress\":\"10.0.0.4\",\"Tags\":[{\"Key\":\"Name\",\"Value\":\"fake\"}]}]}]}\r\n",
        )
        .unwrap();
        let got = describe_instances_with_cli(
            &path.to_string_lossy(),
            Some("us-east-1"),
            None,
        )
        .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "i-123");
        assert_eq!(got[0].public_ip.as_deref(), Some("1.2.3.4"));
        let _ = std::fs::remove_file(&path);
    }
}
