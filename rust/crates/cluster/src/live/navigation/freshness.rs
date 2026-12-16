use crate::models::{NaviItemMeta, NaviLiveState};

/// `state` with every item's receive time moved by `shift` seconds: from the
/// publisher's monotonic clock (the comma's `receivedMonoTimeNanos`) to this
/// device's, for a phone HUD that mirrors the comma's `carrotNavi`.
#[must_use]
pub fn shift_carrot_navi_clock(mut state: NaviLiveState, shift: f64) -> NaviLiveState {
    let moved = |meta: &mut NaviItemMeta| meta.received_mono_s += shift;
    if let Some(item) = &mut state.vehicle {
        moved(&mut item.meta);
    }
    for item in [&mut state.current, &mut state.next].into_iter().flatten() {
        moved(&mut item.meta);
    }
    for item in state.lane_current.iter_mut().chain(&mut state.lane_ahead) {
        moved(&mut item.meta);
    }
    if let Some(item) = &mut state.speed {
        moved(&mut item.meta);
    }
    if let Some(meta) = state
        .traffic_light
        .as_mut()
        .and_then(|item| item.meta.as_mut())
    {
        moved(meta);
    }
    if let Some(item) = &mut state.crossroad {
        moved(&mut item.meta);
    }
    if let Some(item) = &mut state.route {
        moved(&mut item.meta);
    }
    if let Some(item) = &mut state.status {
        moved(&mut item.meta);
    }
    state
}

fn fresh<T: Clone>(
    item: Option<&T>,
    meta: impl Fn(&T) -> Option<&NaviItemMeta>,
    ttl: f64,
    now: f64,
    next: &mut f64,
) -> Option<T> {
    let item = item?;
    let deadline = meta(item)?.received_mono_s + ttl;
    if deadline <= now {
        return None;
    }
    *next = next.min(deadline);
    Some(item.clone())
}

#[must_use]
pub fn fresh_carrot_navi(state: Option<&NaviLiveState>, now: f64) -> (Option<NaviLiveState>, f64) {
    let Some(state) = state else {
        return (None, f64::INFINITY);
    };
    let mut next = f64::INFINITY;
    let result = NaviLiveState {
        generation: state.generation,
        session_id: state.session_id.clone(),
        vehicle: fresh(
            state.vehicle.as_ref(),
            |v| Some(&v.meta),
            6.0,
            now,
            &mut next,
        ),
        current: fresh(
            state.current.as_ref(),
            |v| Some(&v.meta),
            6.0,
            now,
            &mut next,
        ),
        next: fresh(state.next.as_ref(), |v| Some(&v.meta), 6.0, now, &mut next),
        lane_current: fresh(
            state.lane_current.as_ref(),
            |v| Some(&v.meta),
            6.0,
            now,
            &mut next,
        ),
        lane_ahead: state
            .lane_ahead
            .iter()
            .filter_map(|v| fresh(Some(v), |v| Some(&v.meta), 6.0, now, &mut next))
            .collect(),
        speed: fresh(state.speed.as_ref(), |v| Some(&v.meta), 6.0, now, &mut next),
        traffic_light: fresh(
            state.traffic_light.as_ref(),
            |v| v.meta.as_ref(),
            60.0,
            now,
            &mut next,
        ),
        crossroad: fresh(
            state.crossroad.as_ref(),
            |v| Some(&v.meta),
            6.0,
            now,
            &mut next,
        ),
        route: fresh(
            state.route.as_ref(),
            |v| Some(&v.meta),
            30.0,
            now,
            &mut next,
        ),
        status: fresh(
            state.status.as_ref(),
            |v| Some(&v.meta),
            10.0,
            now,
            &mut next,
        ),
    };
    let present = result.vehicle.is_some()
        || result.current.is_some()
        || result.next.is_some()
        || result.lane_current.is_some()
        || !result.lane_ahead.is_empty()
        || result.speed.is_some()
        || result.traffic_light.is_some()
        || result.crossroad.is_some()
        || result.route.is_some()
        || result.status.is_some();
    (present.then_some(result), next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{NaviGuidanceInfo, NaviTrafficLightInfo};

    #[test]
    fn comma_receive_times_live_in_the_phone_clock_once_shifted() {
        // The comma has been up 100 s, the phone 100000 s.
        let meta = NaviItemMeta {
            sequence: 1,
            source_timestamp_ms: 0,
            received_mono_s: 100.0,
        };
        let state = NaviLiveState {
            current: Some(NaviGuidanceInfo {
                meta: meta.clone(),
                ..Default::default()
            }),
            traffic_light: Some(NaviTrafficLightInfo {
                meta: Some(meta),
                ..Default::default()
            }),
            ..Default::default()
        };
        let now = 100_002.0;
        let (unshifted, _) = fresh_carrot_navi(Some(&state), now);
        assert!(unshifted
            .as_ref()
            .and_then(|v| v.current.as_ref())
            .is_none());
        let shifted = shift_carrot_navi_clock(state, 99_900.0);
        let (fresh, next) = fresh_carrot_navi(Some(&shifted), now);
        let fresh = fresh.expect("state");
        let close = |value: f64, want: f64| (value - want).abs() < 1e-9;
        assert!(close(
            fresh.current.expect("current").meta.received_mono_s,
            100_000.0
        ));
        assert!(fresh
            .traffic_light
            .and_then(|v| v.meta)
            .is_some_and(|m| close(m.received_mono_s, 100_000.0)));
        assert!(close(next, 100_006.0));
    }
}
