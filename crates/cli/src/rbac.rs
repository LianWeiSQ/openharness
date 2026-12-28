//! Namespaced deployment examples. Node patch privileges are opt-in.
use openharness_tools::WorkspaceBoundary;
use std::{
    io,
    path::{Path, PathBuf},
};

pub fn manifests(workspace: &Path, preset: &str, ns: &str) -> io::Result<Vec<(PathBuf, String)>> {
    if !matches!(preset, "k8s-triage" | "gpu-doctor") {
        return Ok(vec![]);
    }
    if !(1..=63).contains(&ns.len())
        || ns.starts_with('-')
        || ns.ends_with('-')
        || !ns
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Kubernetes namespace",
        ));
    }
    let dir = WorkspaceBoundary::new(workspace)
        .resolve("deploy/k8s")
        .map_err(io::Error::other)?;
    let mut rbac = format!(
        r#"apiVersion: v1
kind: ServiceAccount
metadata:
  name: openharness-triage
  namespace: {ns}
automountServiceAccountToken: true
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: openharness-triage-role
  namespace: {ns}
rules:
  - apiGroups: [""]
    resources: ["pods", "pods/log", "events", "services", "endpoints", "configmaps"]
    verbs: ["get", "list", "watch"]
  - apiGroups: ["apps"]
    resources: ["deployments", "replicasets", "statefulsets", "daemonsets"]
    verbs: ["get", "list", "watch"]
  - apiGroups: ["metrics.k8s.io"]
    resources: ["pods"]
    verbs: ["get", "list"]
  # Remove this rule for read-only deployments.
  - apiGroups: ["apps"]
    resources: ["deployments", "statefulsets", "daemonsets"]
    verbs: ["patch"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: openharness-triage-binding
  namespace: {ns}
subjects:
  - kind: ServiceAccount
    name: openharness-triage
    namespace: {ns}
roleRef:
  kind: Role
  name: openharness-triage-role
  apiGroup: rbac.authorization.k8s.io
"#
    );
    if preset == "gpu-doctor" {
        rbac.push_str(&format!(
            r#"---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: openharness-gpu-{ns}
rules:
  - apiGroups: [""]
    resources: ["nodes"]
    verbs: ["get", "list", "watch"]
  # Optional cordon permission. Enable only for approved node isolation.
  # - apiGroups: [""]
  #   resources: ["nodes"]
  #   verbs: ["patch"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: openharness-gpu-{ns}
subjects:
  - kind: ServiceAccount
    name: openharness-triage
    namespace: {ns}
roleRef:
  kind: ClusterRole
  name: openharness-gpu-{ns}
  apiGroup: rbac.authorization.k8s.io
"#
        ));
    }
    let pod = format!(
        r#"apiVersion: v1
kind: Pod
metadata:
  name: openharness-{preset}
  namespace: {ns}
spec:
  serviceAccountName: openharness-triage
  securityContext:
    runAsNonRoot: true
    runAsUser: 10001
    runAsGroup: 10001
    fsGroup: 10001
    seccompProfile: {{ type: RuntimeDefault }}
  containers:
    - name: openharness
      # Supply a trusted image containing openharness and the allowed diagnostic tools.
      image: openharness:cluster
      args: ["serve", "--workspace", "/etc/openharness", "--session-root", "/var/lib/openharness/sessions", "--preset", "{preset}"]
      securityContext:
        readOnlyRootFilesystem: true
        allowPrivilegeEscalation: false
        capabilities: {{ drop: ["ALL"] }}
      env:
        - name: HOME
          value: /tmp
        - name: OPENAI_API_KEY
          valueFrom:
            secretKeyRef:
              name: openharness-gateway
              key: api-key
      volumeMounts:
        - name: temp
          mountPath: /tmp
        - name: sessions
          mountPath: /var/lib/openharness/sessions
        - name: config
          mountPath: /etc/openharness
          readOnly: true
  volumes:
    - name: temp
      emptyDir: {{}}
    - name: sessions
      emptyDir: {{}}
    - name: config
      configMap:
        name: openharness-config
"#
    );
    Ok(vec![
        (dir.join(format!("openharness-{preset}-rbac.yaml")), rbac),
        (dir.join(format!("openharness-{preset}-pod.yaml")), pod),
    ])
}
