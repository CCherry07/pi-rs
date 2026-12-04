use std::sync::Arc;

use pi_rpc::json_wire::{session_event_json, session_header_json};
use pi_session::{PiSession, RevisionedAgentSessionEvent, SessionInput, ShellExecutionOptions};
use serde_json::Value;

use super::shell_command;

pub(crate) async fn run_json(session_handle: PiSession, input: SessionInput) -> Result<(), String> {
    let session = session_handle.current();
    let mut subscription = session.subscribe();
    emit(session_header_json(&session.history().header())?);
    let worker = {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            if let Some((command, excluded)) = input
                .images()
                .is_empty()
                .then(|| shell_command(input.text()))
                .flatten()
            {
                session
                    .execute_shell(
                        command,
                        ShellExecutionOptions {
                            exclude_from_context: excluded,
                            ..ShellExecutionOptions::default()
                        },
                    )
                    .await
                    .map(|_| ())
            } else {
                session.prompt(input).await.map(|_| ())
            }
        })
    };
    tokio::pin!(worker);
    loop {
        tokio::select! {
            result = &mut worker => {
                result.map_err(|error| error.to_string())?
                    .map_err(|error| error.to_string())?;
                while let Ok(event) = subscription.events.try_recv() {
                    emit_wire_event(&session, event)?;
                }
                break;
            }
            event = subscription.events.recv() => match event {
                Ok(event) if event.revision > subscription.snapshot.revision => emit_wire_event(&session, event)?,
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    return Err("session event stream lagged during JSON output".to_string());
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }
    Ok(())
}

fn emit_wire_event(
    session: &pi_session::AgentSession,
    event: RevisionedAgentSessionEvent,
) -> Result<(), String> {
    if let Some(value) = session_event_json(event.event, session)? {
        emit(value);
    }
    Ok(())
}

fn emit(value: Value) {
    println!(
        "{}",
        serde_json::to_string(&value).expect("JSON event serialization")
    );
}
