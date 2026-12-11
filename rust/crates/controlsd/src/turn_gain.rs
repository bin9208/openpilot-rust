//! Low-speed turn curvature gain (`TurnCurvGain`, %, 100 = off, 120 = 1.2x).
//!
//! In engaged intersection turns N16 asks for about half the curvature people
//! use. Across the users' drives (2026-12-11, 60-120 degree turns under
//! 30 km/h) people reach 0.10 1/m at +1.5 s after the turn starts, while the
//! model's request (`modelV2.action.desiredCurvature`) levels off at 0.055 on
//! the IONIQ 5 PE, below the 175 degree steering limit (0.066). Half of the
//! engaged turns end with the driver adding steering right after the turn
//! starts, at 40-66 degrees, so the limit is not what stops them. Where
//! drivers added steering, they turned 1.18x (IONIQ 5 PE), 1.28x (EV6),
//! 1.17x (IONIQ PHEV) and 1.01x (Niro) the model's request, as medians.
//!
//! The gain applies only while turning slowly: fully at or below `V_FULL`,
//! fading out by `V_OFF`, and only once the request is past `K_ON` (radius
//! 100 m), reaching full strength at `K_FULL` (radius 50 m). Lane keeping,
//! highway curves and lane changes stay as they are. The car's own steering
//! limits and `clip_curvature` still apply afterwards.

//!
//! `TurnPlanBoost` (%, 0 = off) is the other way, from the closed-loop bench of
//! 2026-12-12 (training PC `noo/turn_gainbench.py`, 130 engaged turns: the model's
//! request moved through the measured controller response, 0.20 s and 0.94x, against
//! the path actually driven). A flat 1.2x fixes the turns drivers had to help (heading
//! short +10.8 -> +1.7 degrees at +5 s) but over-turns the ones the model already
//! drove alone (-1.4 -> -11 degrees, 1.5 -> 3.2 m off). The model's own plan tells
//! them apart: in the helped turns its pure-pursuit curvature 8 m ahead was 1.8x the
//! request, in the good ones 1.4x. So the request is raised only up to a share of
//! the plan's curvature, never lowered: at 65 % the helped turns end 1.5 m off
//! instead of 2.8 m and the good ones 1.9 m instead of 1.5 m.

const V_FULL: f64 = 22. / 3.6;
const V_OFF: f64 = 32. / 3.6;
const K_ON: f64 = 0.01;
const K_FULL: f64 = 0.02;

/// Plan point for [`plan_curvature`], straight-line metres from the car.
const PLAN_LOOKAHEAD_M: f64 = 8.;

/// How much of the gain or boost applies: by speed and by the request's size.
fn weight(curvature: f64, speed: f64) -> f64 {
    let by_speed = ((V_OFF - speed) / (V_OFF - V_FULL)).clamp(0., 1.);
    let by_curvature = ((curvature.abs() - K_ON) / (K_FULL - K_ON)).clamp(0., 1.);
    by_speed * by_curvature
}

/// Pure-pursuit curvature to the plan (`modelV2.position`) point
/// [`PLAN_LOOKAHEAD_M`] from the car, `None` if the plan is shorter.
#[must_use]
pub fn plan_curvature(x: &[f64], y: &[f64]) -> Option<f64> {
    let d = |i: usize| x[i].hypot(y[i]);
    let n = x.len().min(y.len());
    let i = (1..n).find(|&i| d(i) >= PLAN_LOOKAHEAD_M)?;
    let (d0, d1) = (d(i - 1), d(i));
    let f = if d1 > d0 {
        ((PLAN_LOOKAHEAD_M - d0) / (d1 - d0)).clamp(0., 1.)
    } else {
        1.
    };
    let (px, py) = (
        x[i - 1] + f * (x[i] - x[i - 1]),
        y[i - 1] + f * (y[i] - y[i - 1]),
    );
    let r2 = px * px + py * py;
    (r2 > 1. && (2. * py / r2).is_finite()).then(|| 2. * py / r2)
}

/// `TurnPlanBoost`: raise the request toward `share` (`TurnPlanBoost` / 100) of the
/// plan's curvature when the plan turns harder the same way; never lowers it.
#[must_use]
pub fn plan_boost(curvature: f64, speed: f64, path_x: &[f64], path_y: &[f64], share: f64) -> f64 {
    if share.is_nan() || share <= 0. || !curvature.is_finite() {
        return curvature;
    }
    let Some(plan) = plan_curvature(path_x, path_y) else {
        return curvature;
    };
    let target = share.min(1.) * plan;
    if target * curvature <= 0. || target.abs() <= curvature.abs() {
        return curvature;
    }
    curvature + (target - curvature) * weight(curvature, speed)
}

/// Curvature after the gain: `gain` is `TurnCurvGain` / 100.
#[must_use]
pub fn apply(curvature: f64, speed: f64, gain: f64) -> f64 {
    if gain.is_nan() || gain <= 1.0 || !curvature.is_finite() {
        return curvature;
    }
    let gain = gain.min(2.0);
    curvature * (1. + (gain - 1.) * weight(curvature, speed))
}

#[cfg(test)]
mod tests {
    use super::{apply, plan_boost, plan_curvature};

    #[test]
    fn off_at_one_hundred_percent() {
        assert_eq!(apply(0.05, 5., 1.0), 0.05);
        assert_eq!(apply(-0.05, 5., 0.0), -0.05);
    }

    #[test]
    fn full_gain_in_a_slow_turn_both_directions() {
        assert!((apply(0.055, 5., 1.2) - 0.066).abs() < 1e-12);
        assert!((apply(-0.055, 5., 1.2) + 0.066).abs() < 1e-12);
    }

    #[test]
    fn untouched_on_the_highway_and_on_gentle_curves() {
        assert_eq!(apply(0.05, 20., 1.2), 0.05);
        assert_eq!(apply(0.005, 5., 1.2), 0.005);
    }

    #[test]
    fn fades_with_speed_and_curvature() {
        let mid_speed = apply(0.05, (22. + 32.) / 2. / 3.6, 1.2);
        assert!((mid_speed - 0.055).abs() < 1e-9);
        let mid_curvature = apply(0.015, 5., 1.2);
        assert!((mid_curvature - 0.015 * 1.1).abs() < 1e-12);
    }

    #[test]
    fn capped_at_two_and_safe_with_nan() {
        assert!((apply(0.03, 5., 5.0) - 0.06).abs() < 1e-12);
        assert!(apply(f64::NAN, 5., 1.2).is_nan());
    }

    /// A plan on a circle of curvature `k` (points 1 m apart along the arc).
    fn arc(k: f64) -> (Vec<f64>, Vec<f64>) {
        (0..33)
            .map(|i| {
                let s = f64::from(i);
                if k == 0. {
                    (s, 0.)
                } else {
                    ((k * s).sin() / k, (1. - (k * s).cos()) / k)
                }
            })
            .unzip()
    }

    #[test]
    fn plan_curvature_reads_the_arc() {
        let (x, y) = arc(0.08);
        assert!((plan_curvature(&x, &y).unwrap() - 0.08).abs() < 0.002);
        let (x, y) = arc(0.);
        assert!(plan_curvature(&x, &y).unwrap().abs() < 1e-9);
        assert!(plan_curvature(&[0., 1., 2.], &[0., 0., 0.]).is_none());
    }

    #[test]
    fn plan_boost_raises_a_slow_turn_toward_the_plan_share() {
        let (x, y) = arc(0.08);
        let slow = 15. / 3.6;
        let out = plan_boost(0.04, slow, &x, &y, 0.65);
        assert!((out - 0.65 * 0.08).abs() < 0.002, "{out}");
        // Right turns too.
        let (xr, yr): (Vec<f64>, Vec<f64>) = (x.clone(), y.iter().map(|v| -v).collect());
        assert!((plan_boost(-0.04, slow, &xr, &yr, 0.65) + 0.65 * 0.08).abs() < 0.002);
        // Off, fast, straight request, plan the other way, plan not harder: unchanged.
        assert_eq!(plan_boost(0.04, slow, &x, &y, 0.), 0.04);
        assert_eq!(plan_boost(0.04, 40. / 3.6, &x, &y, 0.65), 0.04);
        assert_eq!(plan_boost(0.005, slow, &x, &y, 0.65), 0.005);
        assert_eq!(plan_boost(-0.04, slow, &x, &y, 0.65), -0.04);
        assert_eq!(plan_boost(0.06, slow, &x, &y, 0.65), 0.06);
        assert_eq!(plan_boost(0.04, slow, &[], &[], 0.65), 0.04);
    }
}
