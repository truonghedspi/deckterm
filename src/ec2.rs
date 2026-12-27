//! AWS EC2 inventory and SSM session integration.
//!
//! Inventory uses the AWS CLI (`aws ec2 describe-instances --output json`),
//! honouring the standard AWS credential/region chain. `DECKTERM_AWS_CLI`
//! overrides the `aws` executable (used by tests and custom wrappers).
//! SSM sessions launch through `aws ssm start-session` (requires the AWS CLI
//! and `session-manager-plugin` installed on this machine).

use serde_json::Value;

use crate::config::Profile;
use crate::process::hidden_command;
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
            let s = |k: &str| inst.get(k).and_then(Value::as_str).map(|x| x.to_string());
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
    let out = hidden_command(cli)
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
        environment: None,
        start_dir: None,
    })
}

/// Shell command line that opens an interactive SSM session for `instance_id`.
pub fn ssm_shell_command(
    instance_id: &str,
    region: Option<&str>,
    aws_profile: Option<&str>,
) -> String {
    let mut cmd = format!(
        "aws ssm start-session --target {}",
        shell_quote(instance_id.trim())
    );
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
pub fn ssm_profile(inst: &Ec2Instance, region: Option<&str>, aws_profile: Option<&str>) -> Profile {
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
        environment: None,
        start_dir: None,
    }
}

/// True when the AWS CLI binary exists on PATH (for UI hints).
pub fn cli_available() -> bool {
    hidden_command(&aws_cli()).arg("--version").output().is_ok()
}

/// Environment variables from settings are not used by AWS CLI calls here;
/// AWS CLI reads its own credential chain. Kept so settings/env can extend in
/// one place if needed.
pub fn apply_env(_settings: &AppSettings) {}

/// Minimal XML element tree used to parse EC2 Query API responses.
#[derive(Debug, Clone, Default)]
struct XmlNode {
    name: String,
    text: String,
    children: Vec<XmlNode>,
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn parse_xml(input: &str) -> XmlNode {
    let mut stack: Vec<XmlNode> = vec![XmlNode::default()];
    let mut rest = input;
    while let Some(lt) = rest.find('<') {
        let before = &rest[..lt];
        if !before.trim().is_empty() {
            if let Some(top) = stack.last_mut() {
                top.text.push_str(&xml_unescape(before));
            }
        }
        rest = &rest[lt + 1..];
        let Some(gt) = rest.find('>') else { break };
        let tag = &rest[..gt];
        rest = &rest[gt + 1..];
        if let Some(inner) = tag.strip_prefix('!') {
            let _ = inner;
        } else if let Some(inner) = tag.strip_prefix('?') {
            let _ = inner;
        } else if tag.starts_with('/') {
            if stack.len() > 1 {
                let node = stack.pop().unwrap();
                stack.last_mut().unwrap().children.push(node);
            }
        } else {
            let self_closing = tag.ends_with('/');
            let tag = tag.trim_end_matches('/');
            let name = tag.split_whitespace().next().unwrap_or("").to_string();
            let node = XmlNode {
                name,
                text: String::new(),
                children: Vec::new(),
            };
            if self_closing {
                stack.last_mut().unwrap().children.push(node);
            } else {
                stack.push(node);
            }
        }
    }
    while stack.len() > 1 {
        let node = stack.pop().unwrap();
        stack.last_mut().unwrap().children.push(node);
    }
    stack.pop().unwrap_or_default()
}

fn child_text<'a>(node: &'a XmlNode, name: &str) -> Option<&'a str> {
    node.children
        .iter()
        .find(|c| c.name == name)
        .map(|c| c.text.trim())
        .filter(|t| !t.is_empty())
}

/// Parse the EC2 Query API `DescribeInstancesResponse` XML.
pub fn parse_instances_xml(xml: &str) -> Result<Vec<Ec2Instance>, String> {
    let mut root = parse_xml(xml);
    if root.name.is_empty() && !root.children.is_empty() {
        root = root.children.remove(0);
    }
    let mut found = false;
    let mut out = Vec::new();
    for res_set in root.children.iter().filter(|c| c.name == "reservationSet") {
        found = true;
        for res in res_set.children.iter().filter(|c| c.name == "item") {
            for inst_set in res.children.iter().filter(|c| c.name == "instancesSet") {
                for inst in inst_set.children.iter().filter(|c| c.name == "item") {
                    let Some(id) = child_text(inst, "instanceId") else {
                        continue;
                    };
                    let state = inst
                        .children
                        .iter()
                        .find(|c| c.name == "instanceState")
                        .and_then(|st| child_text(st, "name"))
                        .unwrap_or("unknown")
                        .to_string();
                    let mut name = String::new();
                    if let Some(tags) = inst.children.iter().find(|c| c.name == "tagSet") {
                        for tag in tags.children.iter().filter(|c| c.name == "item") {
                            if child_text(tag, "key") == Some("Name") {
                                name = child_text(tag, "value").unwrap_or("").to_string();
                            }
                        }
                    }
                    let az = inst
                        .children
                        .iter()
                        .find(|c| c.name == "placement")
                        .and_then(|p| child_text(p, "availabilityZone"))
                        .map(str::to_string);
                    out.push(Ec2Instance {
                        id: id.to_string(),
                        name: if name.is_empty() {
                            id.to_string()
                        } else {
                            name
                        },
                        state,
                        instance_type: child_text(inst, "instanceType").unwrap_or("").to_string(),
                        public_ip: child_text(inst, "ipAddress").map(str::to_string),
                        private_ip: child_text(inst, "privateIpAddress").map(str::to_string),
                        availability_zone: az,
                    });
                }
            }
        }
    }
    if !found && !xml.contains("<DescribeInstancesResponse") {
        return Err("response is not an EC2 DescribeInstances XML document".into());
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(out)
}

/// Inventory using built-in SigV4 signing (no AWS CLI required). Accepts
/// credentials explicitly (testable) and honours `DECKTERM_AWS_ENDPOINT` for a
/// custom/mock endpoint.
pub fn describe_instances_sigv4_with(
    creds: &crate::aws_sig::AwsCredentials,
    region: &str,
) -> Result<Vec<Ec2Instance>, String> {
    use crate::aws_sig::{authorization_header_extra, canonical_query, sha256};
    let base = std::env::var("DECKTERM_AWS_ENDPOINT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("https://ec2.{region}.amazonaws.com"));
    let base = base.trim_end_matches('/');
    let (scheme, rest) = base
        .split_once("://")
        .ok_or_else(|| format!("invalid AWS endpoint {base}"))?;
    let (host, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{}", p.trim_end_matches('/'))),
        None => (rest, String::new()),
    };
    let path = if path == "/" { String::new() } else { path };
    let params = vec![
        ("Action".to_string(), "DescribeInstances".to_string()),
        ("Version".to_string(), "2016-11-15".to_string()),
    ];
    let body = canonical_query(&params);
    let payload_hash = crate::aws_sig::hex(&sha256(body.as_bytes()));
    let amz_date = crate::aws_sig::amz_date_now();
    let content_type = "application/x-www-form-urlencoded; charset=utf-8";
    let auth = authorization_header_extra(
        "POST",
        host,
        &path,
        &[],
        &[("content-type", content_type)],
        &payload_hash,
        &amz_date,
        &creds.clone_with_region(region, creds.session_token.clone()),
        "ec2",
    );
    let url = format!(
        "{scheme}://{host}{}{}",
        path,
        if path.is_empty() { "/" } else { "" }
    );
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(30)))
        .http_status_as_error(false)
        .build();
    let agent: ureq::Agent = config.into();
    let mut req = agent
        .post(&url)
        .header("Content-Type", content_type)
        .header("X-Amz-Date", &amz_date)
        .header("Authorization", &auth);
    if let Some(token) = &creds.session_token {
        req = req.header("X-Amz-Security-Token", token);
    }
    let mut resp = req
        .send(body)
        .map_err(|e| format!("EC2 DescribeInstances request failed: {e}"))?;
    let status = resp.status().as_u16();
    let mut text = String::new();
    use std::io::Read;
    resp.body_mut()
        .as_reader()
        .read_to_string(&mut text)
        .map_err(|e| format!("reading EC2 response: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "EC2 DescribeInstances failed (HTTP {status}): {}",
            text.trim()
        ));
    }
    parse_instances_xml(&text)
}

/// Built-in SigV4 inventory with credentials from env / shared files / SSO.
pub fn describe_instances_builtin(
    region: Option<&str>,
    aws_profile: Option<&str>,
) -> Option<Result<Vec<Ec2Instance>, String>> {
    let creds = crate::aws_sig::resolve_credentials(aws_profile)?;
    let region = crate::aws_sig::region_for(region, aws_profile);
    Some(describe_instances_sigv4_with(&creds, &region))
}

/// Prefer built-in SigV4 inventory when credentials are resolvable; otherwise
/// fall back to the AWS CLI.
pub fn describe_instances_auto(
    region: Option<&str>,
    aws_profile: Option<&str>,
) -> Result<Vec<Ec2Instance>, String> {
    let forced_cli = std::env::var("DECKTERM_AWS_CLI")
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if forced_cli {
        return describe_instances(region, aws_profile);
    }
    match describe_instances_builtin(region, aws_profile) {
        Some(result) => result,
        None => describe_instances(region, aws_profile),
    }
}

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
        let path =
            std::env::temp_dir().join(format!("deckterm-fake-aws-{}.cmd", std::process::id()));
        // echo with no shell metacharacters except quotes/braces/commas.
        std::fs::write(
            &path,
            "@echo off\r\necho {\"Reservations\":[{\"Instances\":[{\"InstanceId\":\"i-123\",\"InstanceType\":\"t3.small\",\"State\":{\"Name\":\"running\"},\"PublicIpAddress\":\"1.2.3.4\",\"PrivateIpAddress\":\"10.0.0.4\",\"Tags\":[{\"Key\":\"Name\",\"Value\":\"fake\"}]}]}]}\r\n",
        )
        .unwrap();
        let got =
            describe_instances_with_cli(&path.to_string_lossy(), Some("us-east-1"), None).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "i-123");
        assert_eq!(got[0].public_ip.as_deref(), Some("1.2.3.4"));
        let _ = std::fs::remove_file(&path);
    }
    #[test]
    fn parses_ec2_query_xml_and_signs_builtin_request() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <reservationSet>
    <item>
      <instancesSet>
        <item>
          <instanceId>i-123</instanceId>
          <instanceType>t3.micro</instanceType>
          <ipAddress>1.2.3.4</ipAddress>
          <privateIpAddress>10.0.0.5</privateIpAddress>
          <instanceState><code>16</code><name>running</name></instanceState>
          <placement><availabilityZone>ap-southeast-1a</availabilityZone></placement>
          <tagSet><item><key>Name</key><value>web &amp; api</value></item></tagSet>
        </item>
      </instancesSet>
    </item>
  </reservationSet>
</DescribeInstancesResponse>"#;
        let parsed = parse_instances_xml(xml).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "i-123");
        assert_eq!(parsed[0].name, "web & api");
        assert_eq!(parsed[0].state, "running");
        assert_eq!(parsed[0].public_ip.as_deref(), Some("1.2.3.4"));
        assert_eq!(
            parsed[0].availability_zone.as_deref(),
            Some("ap-southeast-1a")
        );
        assert!(parse_instances_xml("<ErrorResponse/>").is_err());

        // Mock EC2 endpoint verifies SigV4 headers + returns XML.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            use std::io::{Read, Write};
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            let mut start = None;
            let mut len = 0;
            loop {
                let n = sock.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
                if start.is_none() {
                    if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        start = Some(pos + 4);
                        let head = String::from_utf8_lossy(&data[..pos]).to_lowercase();
                        len = head
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse().ok())
                            })
                            .unwrap_or(0);
                    }
                }
                if let Some(s) = start {
                    if data.len() >= s + len {
                        break;
                    }
                }
            }
            let req = String::from_utf8_lossy(&data).to_ascii_lowercase();
            assert!(
                req.contains("aws4-hmac-sha256 credential=akidtest/"),
                "{req}"
            );
            assert!(
                req.contains("signedheaders=content-type;host;x-amz-date"),
                "{req}"
            );
            assert!(req.contains("x-amz-security-token: tok123"), "{req}");
            assert!(
                req.contains("action=describeinstances&version=2016-11-15"),
                "{req}"
            );
            let body = xml;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });
        // Temporarily point endpoint at the mock; serialize env mutation with a mutex.
        // SAFETY: tests may mutate this env var; guarded by TEST_ENV_LOCK below.
        let _guard = crate::ec2::tests::env_lock();
        unsafe { std::env::set_var("DECKTERM_AWS_ENDPOINT", format!("http://{}", addr)) };
        let creds = crate::aws_sig::AwsCredentials {
            access_key_id: "AKIDTEST".into(),
            secret_access_key: "secret".into(),
            session_token: Some("tok123".into()),
            region: "ap-southeast-1".into(),
        };
        let res = describe_instances_sigv4_with(&creds, "ap-southeast-1");
        unsafe { std::env::remove_var("DECKTERM_AWS_ENDPOINT") };
        let list = res.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "web & api");
        server.join().unwrap();
    }

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }
}
