use super::*;

fn sandbox_request(payload: serde_json::Value) -> DaemonRequest {
    let mut request = DaemonRequest::new("t-sandbox", "sandbox");
    if let Some(object) = payload.as_object() {
        for (key, value) in object {
            request.payload.insert(key.clone(), value.clone());
        }
    }
    request
}

fn valid_create_payload(dir: &Path) -> serde_json::Value {
    // The anchored sibling tree of this test's data dir: the
    // only prefix validate_create accepts mounts from.
    let source = crate::sandbox::lifecycle::account_tree(dir)
        .join("alice")
        .join("root");
    serde_json::json!({
        "op": "create",
        "name": "openbutler-sandbox-alice",
        "labels": [["openbutler.account", "alice"]],
        "mounts": [{
            "source": source.display().to_string(),
            "target": "/home/openbutler",
            "readonly": false
        }],
        "privileged": false,
        "network": {"Disabled": null}
    })
}

#[tokio::test]
async fn sandbox_create_reaches_the_transport_after_validation() {
    let dir = temp_data_dir("sandbox-create-ok");
    let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
    let transport = RecordingTransport::default();
    let answer = lifecycle_with(
        &mut admin,
        &dir,
        &sandbox_request(valid_create_payload(&dir)),
        &transport,
    )
    .await
    .expect("a valid create is accepted");
    assert_eq!(answer["name"], "openbutler-sandbox-alice");
    assert_eq!(
        *transport.created.lock().unwrap(),
        vec!["openbutler-sandbox-alice".to_owned()],
        "the validated request is what reached the transport"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sandbox_create_validates_before_the_transport() {
    let dir = temp_data_dir("sandbox-create-refused");
    let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
    let transport = RecordingTransport::default();
    let mut payload = valid_create_payload(&dir);
    payload["privileged"] = serde_json::Value::Bool(true);
    let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
        .await
        .expect_err("privileged must refuse");
    assert!(error.contains("privileged"), "{error}");
    assert!(
        transport.created.lock().unwrap().is_empty(),
        "a refused payload never reaches the transport"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sandbox_state_mounts_never_reach_the_transport() {
    let dir = temp_data_dir("sandbox-state-mount");
    let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
    let transport = RecordingTransport::default();
    let mut payload = valid_create_payload(&dir);
    payload["mounts"][0]["source"] = serde_json::json!("/var/lib/openbutler");
    let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
        .await
        .expect_err("a state mount must refuse");
    assert!(error.contains("refused"), "{error}");
    assert!(transport.created.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sandbox_needs_the_capability_on_a_remote_connection() {
    let dir = temp_data_dir("sandbox-capability");
    let mut member = state_with(&[]);
    let transport = RecordingTransport::default();
    let error = lifecycle_with(
        &mut member,
        &dir,
        &sandbox_request(valid_create_payload(&dir)),
        &transport,
    )
    .await
    .expect_err("a member never reaches the socket");
    assert_eq!(error, "Permission denied.");
    assert!(transport.created.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sandbox_stop_refuses_a_foreign_container_name() {
    let dir = temp_data_dir("sandbox-foreign-name");
    let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
    let transport = RecordingTransport::default();
    let payload = serde_json::json!({ "op": "stop", "name": "redis" });
    let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
        .await
        .expect_err("only sandbox containers are addressable");
    assert!(error.contains("not a sandbox container"), "{error}");
    assert!(transport.stopped.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_plane_binds_loopback_only() {
    let (listener, _port) = bind_plane(0).await.expect("bind the plane");
    assert!(
        listener.local_addr().unwrap().ip().is_loopback(),
        "the control plane is machine-local (spec decision #11)"
    );
}

#[tokio::test]
async fn a_refused_sandbox_op_lands_in_audit_as_failed() {
    let dir = temp_data_dir("sandbox-audit-failed");
    let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
    let transport = RecordingTransport::default();
    let payload = serde_json::json!({ "op": "teleport", "name": "openbutler-sandbox-alice" });
    let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
        .await
        .expect_err("an unknown op refuses");
    assert!(error.contains("unknown op"), "{error}");
    // The refusal is in the audit chain, with the sentence as code.
    fn scan(dir: &Path, hits: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan(&path, hits);
            } else if let Ok(text) = std::fs::read_to_string(&path)
                && text.contains("sandbox_lifecycle")
            {
                hits.push(text);
            }
        }
    }
    let mut hits = Vec::new();
    scan(&dir, &mut hits);
    assert!(
        hits.iter().any(|text| text.contains("\"failed\"")
            && text.contains("teleport openbutler-sandbox-alice")
            && text.contains("unknown op")),
        "the refused op is audited as failed with its sentence: {hits:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sandbox_unknown_op_is_refused() {
    let dir = temp_data_dir("sandbox-unknown-op");
    let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
    let transport = RecordingTransport::default();
    let payload = serde_json::json!({ "op": "teleport" });
    let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
        .await
        .expect_err("only known ops run");
    assert!(error.contains("unknown op"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sandbox_exec_routes_the_argv_and_pins_the_bounds() {
    let dir = temp_data_dir("sandbox-exec");
    let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
    let transport = RecordingTransport::default();

    let payload = serde_json::json!({
        "op": "exec",
        "name": "openbutler-sandbox-alice",
        "command": ["sh", "-c", "echo hi"]
    });
    let answer = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
        .await
        .expect("a bounded argv runs");
    assert_eq!(answer["stdout"], "ok");
    assert_eq!(
        *transport.execs.lock().unwrap(),
        vec![(
            "openbutler-sandbox-alice".to_owned(),
            vec!["sh".to_owned(), "-c".to_owned(), "echo hi".to_owned()],
            None
        )],
        "the validated argv is what reached the transport"
    );

    // A cwd under the workspace mount travels; a foreign one refuses.
    let with_cwd = serde_json::json!({
        "op": "exec",
        "name": "openbutler-sandbox-alice",
        "command": ["pwd"],
        "cwd": "/home/openbutler/src"
    });
    lifecycle_with(&mut admin, &dir, &sandbox_request(with_cwd), &transport)
        .await
        .expect("a mounted cwd runs");
    assert_eq!(
        transport.execs.lock().unwrap().last().unwrap().2,
        Some("/home/openbutler/src".to_owned())
    );
    let bad_cwd = serde_json::json!({
        "op": "exec",
        "name": "openbutler-sandbox-alice",
        "command": ["pwd"],
        "cwd": "/etc"
    });
    let error = lifecycle_with(&mut admin, &dir, &sandbox_request(bad_cwd), &transport)
        .await
        .expect_err("a foreign cwd refuses");
    assert!(error.contains("cwd must stay under"), "{error}");

    // Regression (security hunt): traversal spellings normalize
    // before the prefix check, so `..` cannot smuggle the
    // effective directory out of the mount — and an honest
    // in-mount traversal lands on its collapsed path.
    let traversal = serde_json::json!({
        "op": "exec",
        "name": "openbutler-sandbox-alice",
        "command": ["pwd"],
        "cwd": "/home/openbutler/src/../../etc"
    });
    let error = lifecycle_with(&mut admin, &dir, &sandbox_request(traversal), &transport)
        .await
        .expect_err("a traversing cwd refuses after normalization");
    assert!(error.contains("cwd must stay under"), "{error}");
    let honest = serde_json::json!({
        "op": "exec",
        "name": "openbutler-sandbox-alice",
        "command": ["pwd"],
        "cwd": "/home/openbutler/src/../lib"
    });
    lifecycle_with(&mut admin, &dir, &sandbox_request(honest), &transport)
        .await
        .expect("an in-mount traversal runs normalized");
    assert_eq!(
        transport.execs.lock().unwrap().last().unwrap().2,
        Some("/home/openbutler/lib".to_owned())
    );

    // The bounds: empty, oversized and non-string payloads refuse
    // before the transport sees anything.
    for bad in [
        serde_json::json!({"op": "exec", "name": "openbutler-sandbox-alice", "command": []}),
        serde_json::json!({"op": "exec", "name": "openbutler-sandbox-alice", "command": ["sh", 7]}),
        serde_json::json!({"op": "exec", "name": "openbutler-sandbox-alice", "command": ["sh", ""]}),
    ] {
        let before = transport.execs.lock().unwrap().len();
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(bad), &transport)
            .await
            .expect_err("the bounds refuse");
        assert!(error.contains("Sandbox exec refused"), "{error}");
        assert_eq!(transport.execs.lock().unwrap().len(), before);
    }

    // A foreign container name never reaches the argv either.
    let error = lifecycle_with(
        &mut admin,
        &dir,
        &sandbox_request(serde_json::json!({"op": "exec", "name": "redis", "command": ["sh"]})),
        &transport,
    )
    .await
    .expect_err("only sandbox containers are addressable");
    assert!(error.contains("not a sandbox container"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}
