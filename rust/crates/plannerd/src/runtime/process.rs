use super::{views::Views, Output, Planner};
use crate::{platform::Clock, radar_decode, types::PlannerMode, Error};
use openpilot_cereal::log_capnp::longitudinal_plan::PlanningTrigger;
use openpilot_logging::{Fields, Number, Value};
use openpilot_messaging::state::State;
mod lateral;
mod longitudinal;

pub struct Tick {
    pub trigger: PlanningTrigger,
    pub model_frame_id: u32,
    pub model_updated: bool,
    pub longitudinal_run: bool,
    pub timings: Vec<(String, Number)>,
}

impl Tick {
    pub fn context(&self) -> Fields {
        [
            (
                "planning_trigger".into(),
                Value::Text(
                    match self.trigger {
                        PlanningTrigger::ModelV2 => "modelV2",
                        PlanningTrigger::LiveTracks => "liveTracks",
                    }
                    .into(),
                ),
            ),
            (
                "model_frame_id".into(),
                Value::Integer(i128::from(self.model_frame_id)),
            ),
        ]
        .into_iter()
        .collect()
    }
}

// All three producers stamp events with CLOCK_MONOTONIC. A future trigger
// must never become the lower bound for every following planning cycle.
fn valid_stamp(stamp: u64, now: u64) -> bool {
    stamp != 0 && stamp <= now
}

fn interval_ready(previous: u64, stamp: u64) -> bool {
    previous == 0 || stamp.saturating_sub(previous) >= 25_000_000
}

impl Planner {
    pub fn process(
        &mut self,
        state: &State,
        parameters: &mut impl crate::parameters::Parameters,
        clock: &impl Clock,
        output: &mut impl Output,
    ) -> Result<Tick, Error> {
        let views = Views(state);
        let radar_state = views.radar()?;
        let radar = radar_decode::radar(radar_state)?;
        let radar_topic = state.topic("radarState")?;
        let now = clock.monotonic();
        let now_ns = (now * 1e9).round() as u64;
        let radar_valid = radar_topic.valid
            && radar_topic.alive
            && valid_stamp(radar_topic.log_mono_time, now_ns)
            && radar_decode::healthy(radar_state.get_radar_errors()?);
        if radar_topic.updated {
            self.fast
                .observe(&radar, radar_topic.log_mono_time, radar_valid);
        }
        let live = state.topic("liveTracks")?;
        let recent = live.fresh(now, 0.10) && valid_stamp(live.log_mono_time, now_ns);
        let experimental = views.selfdrive()?.get_experimental_mode();
        let use_live = self.live_tracks
            && !experimental
            && self.carrot.mode == PlannerMode::Acc
            && recent
            && radar_valid
            && self.fast.lead_one_ready(&radar)
            && crate::fast_radar::selection_fresh(radar_topic.log_mono_time, live.log_mono_time)
            && radar_decode::healthy(views.tracks()?.get_errors()?);
        let model_topic = state.topic("modelV2")?;
        let model_ready = model_topic.seen && valid_stamp(model_topic.log_mono_time, now_ns);
        let topic = if use_live { live } else { model_topic };
        let trigger = if use_live {
            PlanningTrigger::LiveTracks
        } else {
            PlanningTrigger::ModelV2
        };
        let run = topic.updated
            && model_ready
            && interval_ready(self.last_longitudinal_ns, topic.log_mono_time);
        let mut tick = Tick {
            trigger,
            model_frame_id: views.model()?.get_frame_id(),
            model_updated: model_topic.updated,
            longitudinal_run: run,
            timings: Vec::new(),
        };
        // Both steps see the same immutable subscriber state. Never keep the
        // decoded trajectories beyond this tick, including on liveTracks ticks.
        let decoded = if run {
            let (elapsed, decoded) =
                self.longitudinal_step(&views, &radar, trigger, parameters, clock, output)?;
            self.last_longitudinal_ns = topic.log_mono_time;
            tick.timings
                .push(("longitudinal_ms".into(), Number::Float(elapsed)));
            Some(decoded)
        } else {
            None
        };
        if model_topic.updated && model_ready {
            let [age, elapsed] = self.lateral_step(&views, decoded, parameters, clock, output)?;
            tick.timings
                .push(("model_age_at_lateral_ms".into(), Number::Float(age)));
            tick.timings
                .push(("lateral_and_assistance_ms".into(), Number::Float(elapsed)));
        }
        Ok(tick)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invalid_trigger_cannot_lock_out_following_plans() {
        let mut previous = 0;
        for (stamp, now, due) in [
            (0, 1, false),
            (100_000_000, 100_000_000, true),
            (u64::MAX, 130_000_000, false),
            (99_000_000, 130_000_000, false),
            (124_999_999, 130_000_000, false),
            (125_000_000, 130_000_000, true),
            (125_000_000, 150_000_000, false),
            (150_000_000, 150_000_000, true),
        ] {
            let ready = valid_stamp(stamp, now) && interval_ready(previous, stamp);
            assert_eq!(ready, due);
            if ready {
                previous = stamp;
            }
        }
    }
}
