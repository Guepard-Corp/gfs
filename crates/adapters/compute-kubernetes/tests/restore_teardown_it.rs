use std::io::Write;
use std::process::{Command, Stdio};

use gfs_compute_kubernetes::KubernetesCompute;
use gfs_domain::ports::compute::InstanceId;

const INSTANCE: &str = "restore-teardown-it";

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
    fn with_published_instance(suffix: &str) -> Self {
        let namespace = Self(format!(
            "gfs-restore-teardown-it-{suffix}-{}",
            std::process::id()
        ));
        let name = &namespace.0;
        let manifest = format!(
            r#"apiVersion: v1
kind: Namespace
metadata:
  name: {name}
---
apiVersion: v1
kind: Service
metadata:
  name: {INSTANCE}-svc
  namespace: {name}
  labels:
    gfs.guepard.run/instance: {INSTANCE}
spec:
  type: NodePort
  selector:
    gfs.guepard.run/instance: {INSTANCE}
  ports:
    - port: 5432
      targetPort: 5432
---
apiVersion: apps/v1
kind: StatefulSet
metadata:
  name: {INSTANCE}
  namespace: {name}
  labels:
    gfs.guepard.run/instance: {INSTANCE}
spec:
  serviceName: {INSTANCE}
  replicas: 0
  selector:
    matchLabels:
      gfs.guepard.run/instance: {INSTANCE}
  template:
    metadata:
      labels:
        gfs.guepard.run/instance: {INSTANCE}
    spec:
      containers:
        - name: db
          image: alpine:3.20
          command: ["sleep", "3600"]
"#
        );
        kubectl(&["apply", "-f", "-"], &manifest);
        namespace
    }

    fn node_port(&self) -> Option<String> {
        let output = Command::new("kubectl")
            .args([
                "-n",
                &self.0,
                "get",
                "service",
                &format!("{INSTANCE}-svc"),
                "-o",
                "jsonpath={.spec.ports[0].nodePort}",
            ])
            .output()
            .expect("kubectl");
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn statefulsets(&self) -> String {
        kubectl(&["-n", &self.0, "get", "statefulsets", "-o", "name"], "")
    }
}

impl Drop for Namespace {
    fn drop(&mut self) {
        let _ = Command::new("kubectl")
            .args(["delete", "namespace", &self.0, "--wait=false"])
            .output();
    }
}

async fn compute_in(namespace: &Namespace) -> KubernetesCompute {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    KubernetesCompute::new(Some(namespace.0.clone()))
        .await
        .expect("kubernetes client")
}

#[tokio::test]
async fn a_restore_teardown_keeps_the_service_and_its_node_port() {
    if !kubernetes_ok() {
        eprintln!("skip: set GFS_K8S_IT=1 with KUBECONFIG on a disposable cluster");
        return;
    }
    let namespace = Namespace::with_published_instance("restore");
    let node_port = namespace.node_port().expect("the service has a node port");
    let compute = compute_in(&namespace).await;

    compute
        .teardown_instance_for_restore(&InstanceId(INSTANCE.to_string()), &[])
        .await
        .expect("teardown");

    assert_eq!(namespace.statefulsets(), "", "the StatefulSet is torn down");
    assert_eq!(
        namespace.node_port(),
        Some(node_port),
        "the Service still holds the node port the restore pins again"
    );
}

#[tokio::test]
async fn a_destroy_teardown_still_removes_the_service() {
    if !kubernetes_ok() {
        eprintln!("skip: set GFS_K8S_IT=1 with KUBECONFIG on a disposable cluster");
        return;
    }
    let namespace = Namespace::with_published_instance("destroy");
    let compute = compute_in(&namespace).await;

    compute
        .teardown_instance_keep_snapshots(&InstanceId(INSTANCE.to_string()), &[])
        .await
        .expect("teardown");

    assert_eq!(namespace.statefulsets(), "");
    assert_eq!(namespace.node_port(), None, "the Service is deleted");
}
