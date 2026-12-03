//! A new contribution in an existing conversation has its own dispatch claim.
//! The predecessor's exact retained result is never reconstructed or changed.
//! Local reservations exclude participating native owners and saved operators;
//! they are not a lock on unrelated editor clients or the remote provider.
use super::*;
use crate::lease::FileLease;

#[cfg(test)]
mod tests;

pub(super) struct Guard {
    pub predecessor: ActionRecord,
    _leases: Vec<FileLease>,
}

/// Session-scoped because active clients, customizations and provider ownership
/// are shared by the chats in a session. Fail rather than wait behind a writer.
pub(super) fn lease(scope: &Path, session: &str) -> Result<FileLease> {
    let directory = scope.join(".conversations");
    std::fs::create_dir_all(&directory).map_err(|_| "cannot open conversation reservations")?;
    let file = store::open_lock(&directory.join(format!("{}.lock", hash(session.as_bytes()))))?;
    file.try_lock()
        .map_err(|_| "conversation has another native owner or saved operator")?;
    Ok(FileLease::acquired(file))
}

fn closed_without_work(action: &ActionRecord) -> bool {
    matches!(
        action.progress,
        Stage::Closed { .. } | Stage::Rejected { .. }
    )
}

/// Scan one current journal atomically. A prepared key has no captured kind or
/// session; it may become a continuation while another session is preparing.
/// Never turn its earlier fallback reference into a supplied-kind assertion.
fn reserve_operation_actions(
    store: &Store,
    operation: &str,
    prior: &ActionRecord,
    predecessor: &ActionRef,
    leases: &mut Vec<FileLease>,
) -> Result<()> {
    let locked = store.lock_operation(operation)?;
    for (key, action) in &locked.record.actions {
        let member = locked.record.reference(key);
        if action.session != prior.session {
            continue;
        }
        let lifetime = store::open_lock(&store.owner_path(&member, "lock"))?;
        lifetime
            .try_lock_shared()
            .map_err(|_| "conversation's prior owner or service is still running")?;
        leases.push(FileLease::acquired(lifetime));
        if action.terminal.is_none() && !closed_without_work(action) {
            return Err("conversation has an active or uncertain native action".into());
        }
        if action.terminal.as_ref().is_some_and(|turn| {
            settlement::local_settlement(turn).is_some()
                || turn["responseParts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|part| {
                        part["kind"] == "error"
                            && part["error"]["_meta"]
                                .get("vscode.copilot.localSettlement")
                                .is_some()
                    })
        }) {
            return Err("conversation has quarantined provider work".into());
        }
        if action.progress.chat() == prior.progress.chat()
            && action.request.predecessor.as_ref() == Some(predecessor)
            && !closed_without_work(action)
        {
            return Err(
                "predecessor already has a contribution; continue that contribution instead".into(),
            );
        }
    }
    Ok(())
}

fn prepare(store: &Store, req: &Start) -> Result<Guard> {
    let reference = req
        .predecessor
        .as_ref()
        .ok_or("continuation requires a predecessor")?;
    // Never nest the current journal lock with another operation's lock.
    let prior = store
        .lock_ref(reference)?
        .record
        .actions
        .get(&reference.key)
        .cloned()
        .ok_or("predecessor has no accepted assignment")?;
    prior
        .progress
        .chat()
        .ok_or("predecessor has no conversation")?;
    if !matches!(prior.progress, Stage::Accepted { .. }) || prior.terminal.is_none() {
        return Err(
            "predecessor's exact terminal result must be retained before continuing".into(),
        );
    }
    if req.target != prior.request.target {
        return Err("continuation target differs from predecessor's captured target".into());
    }
    let (scope, roots, pairs) = admission::conversation_scope(store.root())?;
    let mut leases = vec![lease(&scope, &prior.session)?];
    for root in &roots {
        let member_store = Store::new(root);
        for operation in member_store.operation_ids()? {
            reserve_operation_actions(&member_store, &operation, &prior, reference, &mut leases)?;
        }
    }
    for pair in pairs.iter().filter(|pair| pair.session() == prior.session) {
        // A saved operator takes the same reservation. Its durable receipt is
        // also checked so losing that operator does not make uncertain work idle.
        let receipt: Value = serde_json::from_reader(
            File::open(&pair.receipt).map_err(|_| "saved conversation receipt is unavailable")?,
        )
        .map_err(|_| "saved conversation receipt is invalid")?;
        if receipt["attempt"].is_object()
            && !matches!(
                receipt["attempt"]["outcome"].as_str(),
                Some("complete" | "error" | "cancelled" | "rejected")
            )
        {
            return Err("conversation has an unresolved saved assignment".into());
        }
    }
    if prior
        .route
        .get("pluginRoot")
        .is_some_and(|root| !root.is_null())
    {
        let health = runtime::Health::load(store, reference)?;
        let original = health
            .as_ref()
            .and_then(runtime::Health::plugin_sha256)
            .ok_or("predecessor's plugin content was not recorded")?;
        if crate::assignment::migration::plugin_fingerprint(&prior.route).as_deref()
            != Some(original)
        {
            return Err("predecessor's captured plugin content has changed".into());
        }
    }
    Ok(Guard {
        predecessor: prior,
        _leases: leases,
    })
}

pub(super) fn claim(
    store: &Store,
    req: &Start,
    request: Request,
    request_digest: String,
    managed: bool,
) -> Result<(Value, Option<(Owner, ActionRecord)>)> {
    // Membership and the transport binding cannot switch while claiming. This
    // lease does not replace the separate admission check at the actual write.
    let admission = admission::enter(store.root());
    let checked = if !managed {
        Err("continuation requires a managed launch".into())
    } else if let Err(ref refusal) = admission {
        Err(refusal.reason().into())
    } else {
        prepare(store, req)
    };
    let mut locked = store.lock(&req.original)?;
    // Another owner may have claimed while this one was obtaining a guard.
    if let Some(existing) = locked
        .record
        .actions
        .get(&req.key)
        .map(|a| &a.request_digest)
        .or_else(|| {
            locked
                .record
                .rejections
                .get(&req.key)
                .map(|a| &a.request_digest)
        })
    {
        if existing != &request_digest {
            return Err("action request differs at this address".into());
        }
        return Ok((locked.record.outcome(&req.key), None));
    }
    let guard = match checked {
        Ok(guard) => guard,
        Err(reason) => {
            locked.record.rejections.insert(
                req.key.clone(),
                RejectedAction {
                    request,
                    request_digest,
                    rejection: RouteRejection {
                        code: RejectionCode::ContinuationUnavailable,
                        reason,
                    },
                },
            );
            locked.save()?;
            return Ok((locked.record.outcome(&req.key), None));
        }
    };
    let owner = Owner {
        reference: req.reference()?,
        token: uuid::Uuid::new_v4().to_string(),
        _conversation: Some(guard),
    };
    let prior = &owner._conversation.as_ref().unwrap().predecessor;
    let action = ActionRecord {
        request,
        request_digest,
        route: prior.route.clone(),
        route_digest: prior.route_digest.clone(),
        owner: owner.token.clone(),
        session: prior.session.clone(),
        turn_id: String::new(),
        client_id: uuid::Uuid::new_v4().to_string(),
        client_seq: 2,
        progress: Stage::Located {
            chat: prior.progress.chat().unwrap().into(),
        },
        terminal: None,
        delivery: Some(Delivery {
            pending_message_id: uuid::Uuid::new_v4().to_string(),
            queued: false,
            consumed: None,
        }),
    };
    locked
        .record
        .actions
        .insert(req.key.clone(), action.clone());
    locked.save()?;
    Ok((locked.record.outcome(&req.key), Some((owner, action))))
}

/// Persist only protocol-correlated delivery evidence. A queue acknowledgement
/// is not turn acceptance; consumption supplies the host's turn ID exactly once.
pub(super) fn retain_delivery(
    store: &Store,
    reference: &ActionRef,
    observed: &Delivery,
) -> Result<()> {
    let mut locked = store.lock_ref(reference)?;
    let a = locked
        .record
        .actions
        .get_mut(&reference.key)
        .ok_or("action unavailable")?;
    if !matches!(a.progress, Stage::Sending { .. } | Stage::Accepted { .. }) {
        return Err("delivery evidence precedes send intent".into());
    }
    let delivery = a.delivery.as_mut().ok_or("action is not a continuation")?;
    if delivery.pending_message_id != observed.pending_message_id {
        return Err("delivery evidence names another pending message".into());
    }
    if let Some(consumed) = &observed.consumed {
        if consumed.turn_id.is_empty()
            || delivery
                .consumed
                .as_ref()
                .is_some_and(|old| old != consumed)
        {
            return Err("pending message has conflicting consumption evidence".into());
        }
        delivery.consumed = Some(consumed.clone());
        a.turn_id = consumed.turn_id.clone();
        // The exact host start event establishes acceptance. Evidence about
        // completion still passes the ordinary exact-turn verifier.
        a.progress = Stage::Accepted {
            chat: a.progress.chat().unwrap().into(),
        };
    }
    delivery.queued |= observed.queued || delivery.consumed.is_some();
    locked.save()
}
