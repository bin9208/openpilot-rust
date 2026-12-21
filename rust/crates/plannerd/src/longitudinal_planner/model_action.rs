//! `LongModelAction`: the driving model's own acceleration (`modelV2.action`) in the plan.
//!
//! Springbock and the other openpilot 1.0 models carry a trained action head. comma takes it
//! as `min(plan, model)` in experimental mode only, and carrot's ACC plan never read it. The
//! model can only slow the car down here: it holds a stop (1) or lowers the target (2), and
//! never adds acceleration.

use super::{CarrotPlanner, Input, LongitudinalPlanner};
use crate::{lead::Lead, model::ModelAction, types::PlannerMode};
use openpilot_control_policy::math::minimum;

/// From this lead speed (m/s) the plan follows whatever the model says, so a model that never
/// asks to go cannot leave the car behind.
const LEAD_LEFT_SPEED: f64 = 1.;

fn wants_to_stay(action: &ModelAction) -> bool {
    action.should_stop || action.desired_acceleration <= 0.
}

/// The car stands behind a lead that has not left and the model does not ask to go yet.
fn holds_stop(action: &ModelAction, standstill: bool, lead: &Lead) -> bool {
    standstill && lead.status && lead.v_lead < LEAD_LEFT_SPEED && wants_to_stay(action)
}

impl LongitudinalPlanner {
    pub(super) fn apply_model_action(
        &mut self,
        input: &Input<'_>,
        carrot: &CarrotPlanner,
        reset: bool,
    ) {
        let car = input.carrot.car;
        let level = carrot.config.model_action;
        // Blended (experimental) already takes the minimum in `targets`.
        if level <= 0
            || reset
            || self.mpc.mode != PlannerMode::Acc
            || self.tesla_blended
            || car.gas_pressed
        {
            return;
        }
        let action = &input.carrot.model.action;
        if holds_stop(action, car.standstill, &input.carrot.radar.lead_one) {
            self.should_stop = true;
            self.target_speed = 0.;
            self.target_acceleration = minimum(self.target_acceleration, 0.);
            self.desired_acceleration = minimum(self.desired_acceleration, 0.);
        }
        if level >= 2 {
            self.should_stop |= action.should_stop;
            if action.desired_acceleration < self.target_acceleration {
                self.target_acceleration = action.desired_acceleration;
                self.target_speed = minimum(self.target_speed, action.desired_velocity);
                // The coasting relief would take the model's braking back.
                self.coasting_target = 0.;
                self.coasting.reset();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{holds_stop, Lead, ModelAction};

    #[test]
    fn a_stop_behind_a_standing_lead_waits_for_the_model() {
        let lead = |v_lead| Lead {
            status: true,
            d_rel: 5.5,
            v_lead,
            ..Lead::default()
        };
        let action = |desired_acceleration, should_stop| ModelAction {
            desired_acceleration,
            desired_velocity: 8.,
            should_stop,
        };
        // Route 00000d27 seg 11: green light, plan end 30 km/h, action -0.06.
        assert!(holds_stop(&action(-0.06, false), true, &lead(0.)));
        assert!(holds_stop(&action(0.1, true), true, &lead(0.)));
        assert!(!holds_stop(&action(0.1, false), true, &lead(0.)));
        // Rolling, without a lead, or with the lead leaving the plan decides.
        assert!(!holds_stop(&action(-0.06, false), false, &lead(0.)));
        assert!(!holds_stop(&action(-0.06, false), true, &Lead::default()));
        assert!(!holds_stop(&action(-0.06, false), true, &lead(1.)));
    }
}
