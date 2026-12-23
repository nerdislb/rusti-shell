//! One serialized sysfs worker; slow battery firmware must not hold up audio or inhibitors.
use crate::{ChargeLimitState, ServiceEvent, power, run_cancellable, send_cancellable};
use std::path::PathBuf;
use tokio::sync::{mpsc, watch};

pub(super) enum Request {
    Refresh,
    Set(ChargeLimitState, u8),
}

pub(super) async fn run(
    root: PathBuf,
    mut rx: mpsc::Receiver<Request>,
    events: async_channel::Sender<ServiceEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut previous: Option<power::ChargeLimitDevice> = None;
    let mut request = Request::Refresh;
    while !*shutdown.borrow() && !events.is_closed() {
        let path = root.clone();
        let stop = shutdown.clone();
        // Never detach a timed-out write and then start a second one over it.
        let work = tokio::task::spawn_blocking(move || {
            let device = power::discover_charge_limit_in(&path);
            let mut state = device.as_ref().and_then(power::read_charge_limit_state);
            if let Request::Set(expected, percent) = request
                && expected.writable
                && expected.end_threshold_percent != percent
                && state.as_ref() == Some(&expected)
                && device == previous
                && let Some(dev) = &device
                && !*stop.borrow()
            {
                match power::set_charge_limit(dev, percent) {
                    Ok(updated) => state = Some(updated),
                    Err(err) => {
                        tracing::warn!(error = %err, "charge limit update failed");
                        state = power::read_charge_limit_state(dev);
                    }
                }
            }
            (device, state)
        });
        let Some(result) = run_cancellable(&mut shutdown, work).await else {
            return;
        };
        let (device, state) = result.unwrap_or_else(|_| {
            tracing::warn!("charge limit worker failed");
            (None, None)
        });
        previous = device;
        if !send_cancellable(&events, ServiceEvent::ChargeLimit(state), &mut shutdown).await {
            return;
        }
        let Some(Some(next)) = run_cancellable(&mut shutdown, rx.recv()).await else {
            return;
        };
        request = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn stale_charge_click_cannot_modify_a_replacement_battery() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let root = tempfile::tempdir().expect("private root");
            let bat = root.path().join("BAT0");
            let name = "charge_control_end_threshold";
            fs::create_dir(&bat).expect("battery");
            fs::write(bat.join("type"), "Battery\n").expect("type");
            fs::write(bat.join(name), "90\n").expect("end");
            let (stop, shutdown) = watch::channel(false);
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            let (events, rx_events) = async_channel::bounded(4);
            let task = tokio::spawn(run(root.path().to_owned(), rx, events, shutdown));
            let next = || async {
                let ServiceEvent::ChargeLimit(Some(snapshot)) =
                    rx_events.recv().await.expect("event")
                else {
                    panic!("expected a charge threshold");
                };
                snapshot
            };
            let old = next().await;
            assert_eq!(old.end_threshold_percent, 90);
            let other = root.path().join("BAT1");
            fs::rename(&bat, &other).expect("swap");
            tx.send(Request::Refresh).await.expect("refresh");
            let current = next().await;
            assert_eq!(current.device, "BAT1");
            tx.send(Request::Set(old, 80)).await.expect("stale click");
            assert_eq!(next().await, current);
            assert_eq!(
                fs::read_to_string(other.join(name)).expect("unchanged"),
                "90\n"
            );
            fs::write(other.join(name), "85\n").expect("external change");
            tx.send(Request::Set(current, 80))
                .await
                .expect("stale level");
            let refreshed = next().await;
            assert_eq!(refreshed.end_threshold_percent, 85);
            tx.send(Request::Set(refreshed, 80))
                .await
                .expect("valid click");
            assert_eq!(next().await.end_threshold_percent, 80);
            assert_eq!(
                fs::read_to_string(other.join(name)).expect("updated"),
                "80\n"
            );
            stop.send(true).expect("stop");
            task.await.expect("shutdown");
        })
        .await
        .expect("charge worker timeout");
    }
}
