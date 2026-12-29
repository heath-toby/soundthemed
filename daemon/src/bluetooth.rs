//! Bluetooth device monitoring via BlueZ D-Bus.
//!
//! Plays a sound when a device connects, and tells apart the two ways
//! a link can end:
//!   - disconnected: either side closed the link on purpose (the
//!     device was switched off, or disconnected from this computer)
//!   - connection lost: the link timed out (out of range, flat
//!     battery, interference)
//!
//! The reason comes from the `Disconnected` signal on
//! `org.bluez.Device1` (BlueZ 5.82 and later). Older BlueZ only flips
//! the `Connected` property, so every ended link counts as a plain
//! disconnect there.

use futures_util::StreamExt;
use soundthemed_shared::sound_ids::SoundEvent;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use zbus::zvariant::Value;
use zbus::{Connection, MatchRule, MessageStream};

/// How long to wait for a `Disconnected` signal after `Connected`
/// turns false before deciding BlueZ is too old to send one.
const SIGNAL_GRACE: Duration = Duration::from_millis(500);

/// How long a `Disconnected` signal accounts for a `Connected = false`
/// change on the same device.
const SIGNAL_WINDOW: Duration = Duration::from_secs(5);

/// Devices whose disconnect was already announced from the signal.
type Signalled = Arc<Mutex<HashMap<String, Instant>>>;

/// Start watching Bluetooth device connections.
pub async fn watch(tx: mpsc::Sender<SoundEvent>) {
    if let Err(e) = watch_inner(tx).await {
        log::info!("bluetooth: not available ({e}), skipping");
    }
}

/// The sound for a BlueZ disconnect reason, if any.
fn disconnect_event(reason: &str) -> Option<SoundEvent> {
    match reason {
        "org.bluez.Reason.Timeout" => Some(SoundEvent::BluetoothConnectionLost),
        // Links dropped because the computer is going to sleep
        "org.bluez.Reason.Suspend" => None,
        _ => Some(SoundEvent::BluetoothDisconnected),
    }
}

/// Take the record of a recent `Disconnected` signal for this device.
fn take_signalled(signalled: &Signalled, path: &str) -> bool {
    signalled
        .lock()
        .unwrap()
        .remove(path)
        .is_some_and(|at| at.elapsed() < SIGNAL_WINDOW)
}

async fn watch_inner(tx: mpsc::Sender<SoundEvent>) -> zbus::Result<()> {
    let connection = Connection::system().await?;

    let disconnected_rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.bluez")?
        .interface("org.bluez.Device1")?
        .member("Disconnected")?
        .build();
    let properties_rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.bluez")?
        .interface("org.freedesktop.DBus.Properties")?
        .member("PropertiesChanged")?
        .arg(0, "org.bluez.Device1")?
        .build();

    let disconnects =
        MessageStream::for_match_rule(disconnected_rule, &connection, Some(32)).await?;
    let properties = MessageStream::for_match_rule(properties_rule, &connection, Some(32)).await?;
    let mut messages = futures_util::stream::select(disconnects, properties);

    log::info!("bluetooth: watching device connections");

    let signalled: Signalled = Arc::default();

    while let Some(msg) = messages.next().await {
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let Some(path) = header.path().map(|p| p.to_string()) else {
            continue;
        };
        let member = header.member().map(|m| m.to_string()).unwrap_or_default();
        let body = msg.body();

        let event = if member == "Disconnected" {
            let Ok((reason, message)) = body.deserialize::<(String, String)>() else {
                continue;
            };
            log::info!("bluetooth: {path} disconnected ({reason}: {message})");
            signalled.lock().unwrap().insert(path, Instant::now());
            disconnect_event(&reason)
        } else {
            let Ok((_, changed, _)) =
                body.deserialize::<(String, HashMap<String, Value<'_>>, Vec<String>)>()
            else {
                continue;
            };
            match changed.get("Connected") {
                Some(Value::Bool(true)) => {
                    log::info!("bluetooth: {path} connected");
                    Some(SoundEvent::BluetoothConnected)
                }
                Some(Value::Bool(false)) => {
                    if !take_signalled(&signalled, &path) {
                        // No signal yet: it may still be on its way, or
                        // this BlueZ never sends one.
                        let signalled = Arc::clone(&signalled);
                        let tx = tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(SIGNAL_GRACE).await;
                            if !take_signalled(&signalled, &path) {
                                log::info!("bluetooth: {path} disconnected (no reason given)");
                                let _ = tx.send(SoundEvent::BluetoothDisconnected).await;
                            }
                        });
                    }
                    None
                }
                _ => None,
            }
        };

        if let Some(event) = event
            && tx.send(event).await.is_err()
        {
            break;
        }
    }

    Ok(())
}
