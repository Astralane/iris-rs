use anyhow::Context;
use futures_util::{Stream, StreamExt};
use solana_client::nonblocking::{pubsub_client::PubsubClient, rpc_client::RpcClient};
use solana_rpc_client_api::response::SlotUpdate;
use solana_tpu_client_next::node_address_service::{
    LeaderTpuCacheServiceConfig, NodeAddressProvider, NodeAddressService, SlotEvent,
};
use std::{future::Future, sync::Arc, time::Duration};
use thiserror::Error;
use tokio::{
    sync::mpsc::{self, error::SendTimeoutError, Sender},
    task::JoinHandle,
    time::{sleep_until, Instant},
};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

const WEBSOCKET_STALL_TIMEOUT: Duration = Duration::from_secs(30);
const SLOT_EVENT_SEND_TIMEOUT: Duration = Duration::from_millis(100);
const LEADER_TELEMETRY_INTERVAL: Duration = Duration::from_secs(5);

pub async fn start_websocket_leader_updates(
    rpc_client: Arc<RpcClient>,
    websocket_url: String,
    config: LeaderTpuCacheServiceConfig,
    cancel: CancellationToken,
) -> anyhow::Result<NodeAddressProvider> {
    let leader_updates_cancel = cancel.child_token();
    let startup_guard = leader_updates_cancel.clone().drop_guard();
    let (slot_events, websocket_task) =
        spawn_websocket_slot_event_stream(websocket_url, leader_updates_cancel.clone());
    let (leader_provider, mut node_address_service) = NodeAddressService::run(
        rpc_client,
        slot_events,
        config,
        leader_updates_cancel.clone(),
    )
    .await
    .context("cannot start node address service")?;
    startup_guard.disarm();

    tokio::spawn(async move {
        leader_updates_cancel.cancelled().await;
        if let Err(error) = node_address_service.shutdown().await {
            error!(?error, "failed to shut down node address service");
        }
        if let Err(error) = websocket_task.await {
            error!(?error, "failed to join slot-update websocket task");
        }
    });
    Ok(leader_provider)
}

fn spawn_websocket_slot_event_stream(
    websocket_url: String,
    cancel: CancellationToken,
) -> (ReceiverStream<SlotEvent>, JoinHandle<()>) {
    let (sender, receiver) = mpsc::channel(256);
    let task = tokio::spawn(async move {
        if let Err(error) = run_websocket_subscription(websocket_url, sender, cancel).await {
            error!(
                ?error,
                timeout_seconds = WEBSOCKET_STALL_TIMEOUT.as_secs(),
                "slot-update websocket failed; terminating Iris"
            );
            std::process::abort();
        }
    });
    (ReceiverStream::new(receiver), task)
}

async fn run_websocket_subscription(
    websocket_url: String,
    sender: Sender<SlotEvent>,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let startup = Instant::now();
    let Some(pubsub_client) = await_websocket_startup(
        PubsubClient::new(websocket_url),
        &cancel,
        startup + WEBSOCKET_STALL_TIMEOUT,
    )
    .await
    .context("cannot connect to slot-update websocket")?
    else {
        return Ok(());
    };
    let Some((mut notifications, unsubscribe)) = await_websocket_startup(
        pubsub_client.slot_updates_subscribe(),
        &cancel,
        startup + WEBSOCKET_STALL_TIMEOUT,
    )
    .await
    .context("cannot subscribe to slot updates")?
    else {
        return Ok(());
    };

    forward_leader_slot_events(
        &mut notifications,
        &sender,
        &cancel,
        startup,
        WEBSOCKET_STALL_TIMEOUT,
    )
    .await?;

    // The notification stream borrows the client and must be dropped first.
    drop(notifications);
    let shutdown = async {
        unsubscribe().await;
        pubsub_client.shutdown().await
    };
    match tokio::time::timeout(Duration::from_secs(5), shutdown).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => warn!(?error, "cannot shut down slot-update websocket"),
        Err(_) => warn!("timed out shutting down slot-update websocket"),
    }
    info!("slot-update websocket stopped");
    Ok(())
}

#[derive(Debug, Error, PartialEq, Eq)]
enum NotificationError {
    #[error("slot-update websocket subscription ended")]
    Closed,
    #[error("no leader slot event delivered for {0:?}")]
    Stalled(Duration),
}

async fn await_websocket_startup<T, E>(
    startup: impl Future<Output = Result<T, E>>,
    cancel: &CancellationToken,
    deadline: Instant,
) -> anyhow::Result<Option<T>>
where
    E: std::error::Error + Send + Sync + 'static,
{
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(None),
        _ = sleep_until(deadline) => anyhow::bail!("slot-update websocket startup timed out"),
        result = startup => Ok(Some(result?)),
    }
}

async fn forward_leader_slot_events(
    notifications: &mut (impl Stream<Item = SlotUpdate> + Unpin),
    sender: &Sender<SlotEvent>,
    cancel: &CancellationToken,
    startup: Instant,
    stall_timeout: Duration,
) -> anyhow::Result<()> {
    let mut last_delivery = startup;
    let mut last_delivered_slot = None;
    let stall_deadline = sleep_until(last_delivery + stall_timeout);
    tokio::pin!(stall_deadline);
    let mut age_tick = tokio::time::interval(Duration::from_secs(1));
    let mut telemetry_tick = tokio::time::interval_at(
        startup + LEADER_TELEMETRY_INTERVAL,
        LEADER_TELEMETRY_INTERVAL,
    );
    telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let event_age = metrics::gauge!("iris_leader_slot_event_age_seconds");
    loop {
        // A continuously ready stream must yield so Tokio can advance the watchdog.
        tokio::task::consume_budget().await;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            _ = &mut stall_deadline => return Err(NotificationError::Stalled(stall_timeout).into()),
            _ = age_tick.tick() => event_age.set(last_delivery.elapsed().as_secs_f64()),
            _ = telemetry_tick.tick() => {
                info!(
                    iris_leader_slot_event_age_seconds = last_delivery.elapsed().as_secs_f64(),
                    last_delivered_slot,
                    watchdog_timeout_seconds = stall_timeout.as_secs(),
                    "leader slot telemetry"
                );
            }
            notification = notifications.next() => {
                let update = notification.ok_or(NotificationError::Closed)?;
                let Some(event) = map_websocket_update_to_slot_event(update) else {
                    continue;
                };
                let slot = event.slot();
                match sender.send_timeout(event, SLOT_EVENT_SEND_TIMEOUT).await {
                    Ok(()) => {
                        last_delivered_slot = Some(slot);
                        last_delivery = Instant::now();
                        stall_deadline.as_mut().reset(last_delivery + stall_timeout);
                        event_age.set(0.0);
                    }
                    Err(SendTimeoutError::Closed(_)) if cancel.is_cancelled() => return Ok(()),
                    Err(SendTimeoutError::Closed(_)) => anyhow::bail!("slot-event consumer unexpectedly stopped"),
                    Err(SendTimeoutError::Timeout(_)) => warn!("slot-event consumer is not keeping up"),
                }
            }
        }
    }
}

fn map_websocket_update_to_slot_event(update: SlotUpdate) -> Option<SlotEvent> {
    match update {
        SlotUpdate::FirstShredReceived { slot, .. } => Some(SlotEvent::Start(slot)),
        SlotUpdate::Completed { slot, .. } => Some(SlotEvent::End(slot)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use tracing::instrument::WithSubscriber;

    #[tokio::test(start_paused = true)]
    async fn quiet_leader_feed_logs_the_last_delivered_slot_and_age() {
        use opentelemetry::logs::AnyValue;
        use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
        use opentelemetry_sdk::logs::{InMemoryLogExporter, SdkLoggerProvider};
        use tracing_subscriber::layer::SubscriberExt;

        let exporter = InMemoryLogExporter::default();
        let provider = SdkLoggerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber =
            tracing_subscriber::registry().with(OpenTelemetryTracingBridge::new(&provider));
        let (sender, _receiver) = mpsc::channel(1);
        let mut notifications = stream::iter([SlotUpdate::Completed {
            slot: 42,
            timestamp: 0,
        }])
        .chain(stream::pending());
        let cancel = CancellationToken::new();
        let forward = forward_leader_slot_events(
            &mut notifications,
            &sender,
            &cancel,
            Instant::now(),
            WEBSOCKET_STALL_TIMEOUT,
        )
        .with_subscriber(subscriber);
        tokio::select! {
            result = forward => result.unwrap(),
            _ = tokio::time::sleep(LEADER_TELEMETRY_INTERVAL + Duration::from_millis(1)) => {}
        }
        let logs = exporter.get_emitted_logs().unwrap();
        assert_eq!(logs.len(), 1);
        let attributes = || logs[0].record.attributes_iter();
        assert!(attributes().any(
            |(key, value)| key.as_str() == "last_delivered_slot" && *value == AnyValue::Int(42)
        ));
        assert!(attributes().any(|(key, value)| key.as_str()
            == "iris_leader_slot_event_age_seconds"
            && *value == AnyValue::Double(5.0)));
    }

    #[tokio::test]
    async fn startup_timeout_and_cancellation_cover_pending_handshakes() {
        let cancel = CancellationToken::new();
        let pending_handshake = || std::future::pending::<std::io::Result<()>>();
        let deadline = Instant::now() + Duration::from_millis(10);
        assert!(
            await_websocket_startup(pending_handshake(), &cancel, deadline)
                .await
                .is_err()
        );
        cancel.cancel();
        assert_eq!(
            await_websocket_startup(pending_handshake(), &cancel, deadline)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn cancellation_wins_over_subscription_closure() {
        let (sender, _receiver) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        cancel.cancel();
        forward_leader_slot_events(
            &mut stream::empty(),
            &sender,
            &cancel,
            Instant::now(),
            WEBSOCKET_STALL_TIMEOUT,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn closed_subscription_is_a_failure() {
        let (sender, _receiver) = mpsc::channel(1);
        let error = forward_leader_slot_events(
            &mut stream::empty(),
            &sender,
            &CancellationToken::new(),
            Instant::now(),
            WEBSOCKET_STALL_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&NotificationError::Closed));
    }

    #[tokio::test]
    async fn unrelated_notifications_cannot_keep_stale_leaders_alive() {
        let (sender, _receiver) = mpsc::channel(1);
        let mut notifications = stream::repeat_with(|| SlotUpdate::Root {
            slot: 42,
            timestamp: 0,
        });
        let timeout = Duration::from_millis(10);
        let error = forward_leader_slot_events(
            &mut notifications,
            &sender,
            &CancellationToken::new(),
            Instant::now(),
            timeout,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.downcast_ref(),
            Some(&NotificationError::Stalled(timeout))
        );
    }

    #[tokio::test]
    async fn leader_events_reach_the_cache_before_a_silent_stream_stalls() {
        let (sender, mut receiver) = mpsc::channel(2);
        let mut notifications = stream::iter([
            SlotUpdate::FirstShredReceived {
                slot: 42,
                timestamp: 0,
            },
            SlotUpdate::Completed {
                slot: 42,
                timestamp: 0,
            },
        ])
        .chain(stream::pending());
        let timeout = Duration::from_millis(20);
        let error = forward_leader_slot_events(
            &mut notifications,
            &sender,
            &CancellationToken::new(),
            Instant::now(),
            timeout,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.downcast_ref(),
            Some(&NotificationError::Stalled(timeout))
        );
        assert!(matches!(receiver.try_recv(), Ok(SlotEvent::Start(42))));
        assert!(matches!(receiver.try_recv(), Ok(SlotEvent::End(42))));
    }
}
