use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use gfs_compute_kubernetes::KubernetesCompute;
use gfs_domain::ports::compute::{Compute, ComputeError, InstanceId};

const INSTANCE: &str = "put-file-it";

fn kubernetes_ok() -> bool {
    std::env::var("GFS_K8S_IT").ok().as_deref() == Some("1")
        && Command::new("kubectl")
            .args(["version", "--request-timeout=5s"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

fn kubectl(args: &[&str], stdin: &str) -> String {
    let mut child = Command::new("kubectl")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("kubectl");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    let output = child.wait_with_output().expect("kubectl output");
    assert!(
        output.status.success(),
        "kubectl {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct Namespace(String);

impl Namespace {
    fn with_running_instance() -> Self {
        let namespace = Self(format!("gfs-put-file-it-{}", std::process::id()));
        let name = &namespace.0;
        let manifest = format!(
            r#"apiVersion: v1
kind: Namespace
metadata:
  name: {name}
---
apiVersion: apps/v1
kind: StatefulSet
metadata:
  name: {INSTANCE}
  namespace: {name}
spec:
  serviceName: {INSTANCE}
  replicas: 1
  selector:
    matchLabels:
      gfs.guepard.run/instance: {INSTANCE}
  template:
    metadata:
      labels:
        gfs.guepard.run/instance: {INSTANCE}
    spec:
      terminationGracePeriodSeconds: 0
      containers:
        - name: db
          image: alpine:3.20
          imagePullPolicy: IfNotPresent
          command: ["sleep", "3600"]
          readinessProbe:
            exec:
              command: ["true"]
"#
        );
        kubectl(&["apply", "-f", "-"], &manifest);
        kubectl(
            &[
                "-n",
                name,
                "rollout",
                "status",
                "statefulset",
                INSTANCE,
                "--timeout=180s",
            ],
            "",
        );
        namespace
    }

    fn sh(&self, command: &str) -> String {
        let pod = format!("{INSTANCE}-0");
        kubectl(
            &[
                "-n", &self.0, "exec", &pod, "-c", "db", "--", "sh", "-c", command,
            ],
            "",
        )
    }
}

impl Drop for Namespace {
    fn drop(&mut self) {
        let _ = Command::new("kubectl")
            .args(["delete", "namespace", &self.0, "--wait=false"])
            .output();
    }
}

fn sha256_hex(content: &[u8]) -> String {
    let file = tempfile::NamedTempFile::new().expect("tempfile");
    std::fs::write(file.path(), content).expect("write");
    let output = Command::new("shasum")
        .args(["-a", "256"])
        .arg(file.path())
        .output()
        .expect("shasum");
    String::from_utf8_lossy(&output.stdout)[..64].to_string()
}

#[tokio::test]
async fn put_file_streams_files_into_the_db_container_of_a_running_instance() {
    if !kubernetes_ok() {
        eprintln!("skip: set GFS_K8S_IT=1 with KUBECONFIG on a disposable cluster");
        return;
    }
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let namespace = Namespace::with_running_instance();
    let compute = KubernetesCompute::new(Some(namespace.0.clone()))
        .await
        .expect("kubernetes client");
    let instance = InstanceId(INSTANCE.to_string());
    let dir = Path::new("/var/lib/data/.guepard_extensions");

    compute
        .put_file(&instance, dir, "installed.json", b"first and longer")
        .await
        .expect("first put");
    compute
        .put_file(&instance, dir, "installed.json", b"{\"version\":1}")
        .await
        .expect("second put");
    assert_eq!(
        namespace.sh("cat /var/lib/data/.guepard_extensions/installed.json"),
        "{\"version\":1}"
    );

    let large: Vec<u8> = (0..100 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    compute
        .put_file(&instance, dir, "postgis-3.6.1.tar.zst", &large)
        .await
        .expect("large put");
    assert_eq!(
        namespace
            .sh("sha256sum /var/lib/data/.guepard_extensions/postgis-3.6.1.tar.zst | cut -c1-64"),
        sha256_hex(&large)
    );
    assert_eq!(
        namespace.sh("ls -A /var/lib/data/.guepard_extensions | sort | tr '\\n' ' '"),
        "installed.json postgis-3.6.1.tar.zst"
    );

    let unwritable = compute
        .put_file(&instance, Path::new("/proc/absent"), "a.json", b"{}")
        .await;
    assert!(
        matches!(&unwritable, Err(ComputeError::Internal(m)) if m.contains("exited with")),
        "{unwritable:?}"
    );
}
