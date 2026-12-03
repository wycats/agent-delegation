use super::*;

fn snapshots(state: Option<Value>) -> SessionSnapshots {
    let snapshots = state
        .into_iter()
        .map(|state| {
            json!({
                "resource":"ahp-session:/original", "state":state, "fromSeq":7
            })
        })
        .collect::<Vec<_>>();
    SessionSnapshots::from_initialize(
        &json!({"snapshots":snapshots}),
        &session_channels(&["ahp-session:/original"]).unwrap(),
    )
    .unwrap()
}

#[test]
fn cache_reads_admit_only_root_and_exact_sessions() {
    assert_eq!(
        session_channels(&["ahp-session:/one", "ahp-session:/one", "ahp-session:/two"]).unwrap(),
        ["ahp-root://", "ahp-session:/one", "ahp-session:/two"]
    );
    for forbidden in [
        "ahp-chat:/one",
        "ahp-session:/one/chat",
        "ahp-session:/",
        "ahp-session://one",
        "ahp-session:/one?restore=true",
        "ahp-session:/one#chat",
    ] {
        assert!(session_channels(&[forbidden]).is_err(), "{forbidden}");
    }
    let channels = session_channels(&["ahp-session:/original"]).unwrap();
    for bad in [
        json!({}),
        json!({"snapshots":[{"resource":"ahp-chat:/original","state":{},"fromSeq":1}]}),
        json!({"snapshots":[{"resource":"ahp-session:/original","state":{},"fromSeq":1},{"resource":"ahp-session:/original","state":{},"fromSeq":2}]}),
    ] {
        assert!(SessionSnapshots::from_initialize(&bad, &channels).is_err());
    }
}

#[test]
fn unavailable_cache_and_unreported_queue_are_not_idle() {
    for state in [
        None,
        Some(json!({"chats":[]})),
        Some(json!({"chats":[{"resource":"ahp-chat:/original"}]})),
    ] {
        let observed = snapshots(state);
        let activity = observed.activity("ahp-session:/original", "ahp-chat:/original");
        assert_eq!(activity["activity"], "unknown");
        assert!(activity["turnActive"].is_null());
        assert_eq!(activity["queue"], "unreported");
    }
    // A root count denotes non-disposed sessions, not active turns.
    let root_only = SessionSnapshots::from_initialize(
        &json!({"snapshots":[
            {"resource":"ahp-root://","state":{"activeSessions":0},"fromSeq":1}
        ]}),
        &session_channels(&["ahp-session:/original"]).unwrap(),
    )
    .unwrap();
    assert!(
        root_only.activity("ahp-session:/original", "ahp-chat:/original")["turnActive"].is_null()
    );
}

#[test]
fn activity_uses_exact_chat_status_bits_not_any_recorded_turn_id() {
    for (status, active) in [
        (1, Some(false)),
        (2, Some(false)),
        (8, Some(true)),
        (24, Some(true)),
        (40, Some(true)),
        (0, None),
        (16, None),
    ] {
        let observed = snapshots(Some(json!({"status":8,"chats":[
            {"resource":"ahp-chat:/other","status":8},
            {"resource":"ahp-chat:/original","status":status}
        ]})));
        let activity = observed.activity("ahp-session:/original", "ahp-chat:/original");
        assert_eq!(activity["turnActive"], json!(active));
        assert!(activity.get("turnId").is_none());
        assert_eq!(activity["queue"], "unreported");
    }
}

#[tokio::test]
async fn recovered_resource_connection_never_subscribes_or_claims_exact_turn_liveness() {
    let (root, mut ahp, mut peer) = super::tests::pair(true).await;
    ahp.role = Role::Service;
    let action = ActionRecord {
        request: Request {
            kind: "start".into(),
            predecessor: None,
            target: "fixture".into(),
            prompt: "original".into(),
        },
        request_digest: "request".into(),
        route: ahp.route.clone(),
        route_digest: "route".into(),
        owner: "owner".into(),
        session: "ahp-session:/original".into(),
        turn_id: "accepted".into(),
        client_id: "owner".into(),
        client_seq: 1,
        progress: Stage::Accepted {
            chat: "ahp-chat:/original".into(),
        },
        terminal: None,
        delivery: None,
    };
    let workspace = url::Url::from_directory_path(root.path())
        .unwrap()
        .to_string();
    let state = json!({"provider":"fixture","workingDirectories":[workspace],
        "chats":[{"resource":"ahp-chat:/original","status":8}],"activeClients":[{"clientId":"owner"}]});
    let original_nonce = ahp.nonce();
    let server = tokio::spawn(async move {
        let request: Value =
            serde_json::from_slice(&peer.next().await.unwrap().unwrap().into_data()).unwrap();
        assert_eq!(request["method"], "initialize");
        assert_eq!(request["params"]["clientId"], "owner");
        assert_eq!(
            request["params"]["initialSubscriptions"],
            json!(["ahp-root://", "ahp-session:/original"])
        );
        peer.send(Message::text(
            json!({"jsonrpc":"2.0","id":request["id"],"result":{
                "protocolVersion":"1.1.0","serverSeq":7,"snapshots":[
                    {"resource":"ahp-session:/original","state":state,"fromSeq":7}
                ],"_meta":{"vscode.readSavedChat":true,"vscode.readSavedChat.acceptedTurn":1}
            }})
            .to_string(),
        ))
        .await
        .unwrap();
        assert!(
            timeout(Duration::from_millis(30), peer.next())
                .await
                .is_err(),
            "no subscribe, publish or prompt is part of checking cached activity"
        );
    });
    ahp.initialize_service(&action).await.unwrap();
    assert_eq!(ahp.nonce(), original_nonce);
    assert!(!ahp.causal);
    assert!(
        ahp.observe(&action, &"ahp-chat:/original".into())
            .await
            .is_err()
    );
    assert!(matches!(
        ahp.service_claim(&action, "ahp-chat:/original", &snapshots(None))
            .unwrap(),
        ServiceClaim::Unverified
    ));
    server.await.unwrap();
}
