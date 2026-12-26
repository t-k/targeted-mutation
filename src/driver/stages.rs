//! How long the phases of a run take.

use std::time::{Duration, Instant};

use crate::report::{MutantsTimings, Timings};

/// The phases of a run, as [`Timings`] reports them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    Setup,
    Build,
    Baseline,
    Mutants,
    Audit,
    Effects,
    SourceMutants,
    Changes,
    Witnesses,
    Report,
}

/// Every moment from [`StageClock::start`] to [`StageClock::timings`] counts for the stage
/// entered last, so nothing is left out and nothing is counted twice.
pub(super) struct StageClock {
    stage: Stage,
    entered: Instant,
    mutants: Option<[Duration; 3]>,
    spent: [Duration; Stage::Report as usize + 1],
}

impl StageClock {
    pub(super) fn start() -> Self {
        Self {
            stage: Stage::Setup,
            entered: Instant::now(),
            mutants: None,
            spent: Default::default(),
        }
    }

    /// A stage can be entered again: its times are added up.
    pub(super) fn enter(&mut self, stage: Stage) {
        self.enter_at(stage, Instant::now());
    }

    fn enter_at(&mut self, stage: Stage, now: Instant) {
        self.spent[self.stage as usize] += now.saturating_duration_since(self.entered);
        self.stage = stage;
        self.entered = now;
    }

    // These intervals overlap the stage clock and never advance it.
    pub(super) fn add_mutants_first_pass(&mut self, elapsed: Duration) {
        self.mutants.get_or_insert_default()[0] += elapsed;
    }

    pub(super) fn add_mutants_recheck(&mut self, elapsed: Duration) {
        self.mutants.get_or_insert_default()[1] += elapsed;
    }

    pub(super) fn add_mutants_premeasure(&mut self, elapsed: Duration) {
        self.mutants.get_or_insert_default()[2] += elapsed;
    }

    pub(super) fn timings(self) -> Timings {
        self.timings_at(Instant::now())
    }

    fn timings_at(mut self, now: Instant) -> Timings {
        self.enter_at(self.stage, now);
        let mut timings = timings_of(&self.spent);
        timings.mutants_detail = self.mutants.map(|times| {
            let [first_pass_seconds, recheck_seconds, premeasure_seconds] =
                times.map(|time| (time.as_secs_f64() * 1000.0).round() / 1000.0);
            MutantsTimings {
                first_pass_seconds,
                recheck_seconds,
                premeasure_seconds,
            }
        });
        timings
    }
}

fn timings_of(spent: &[Duration; Stage::Report as usize + 1]) -> Timings {
    // The total is that of the rounded numbers, so that they add up in the report.
    let millis = spent.map(|time| (time.as_secs_f64() * 1000.0).round());
    let seconds = |stage: Stage| millis[stage as usize] / 1000.0;
    Timings {
        setup_seconds: seconds(Stage::Setup),
        build_seconds: seconds(Stage::Build),
        baseline_seconds: seconds(Stage::Baseline),
        mutants_detail: None,
        mutants_seconds: seconds(Stage::Mutants),
        audit_seconds: seconds(Stage::Audit),
        effects_seconds: seconds(Stage::Effects),
        source_mutants_seconds: seconds(Stage::SourceMutants),
        changes_seconds: seconds(Stage::Changes),
        witnesses_seconds: seconds(Stage::Witnesses),
        report_seconds: seconds(Stage::Report),
        total_seconds: millis.iter().sum::<f64>() / 1000.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutant_details_accumulate_before_rounding_without_changing_totals() {
        let mut clock = StageClock::start();
        clock.enter(Stage::Mutants);
        for _ in 0..2 {
            clock.add_mutants_first_pass(Duration::from_micros(400));
            clock.add_mutants_recheck(Duration::from_millis(2));
            clock.add_mutants_premeasure(Duration::from_millis(3));
        }
        clock.enter_at(Stage::Report, clock.entered + Duration::from_millis(11));
        let expected = timings_of(&clock.spent);
        let now = clock.entered;
        let mut actual = clock.timings_at(now);
        let value = serde_json::to_value(actual).unwrap();
        assert_eq!(
            value["mutants_detail"],
            serde_json::json!({
                "first_pass_seconds": 0.001, "recheck_seconds": 0.004, "premeasure_seconds": 0.006
            })
        );
        actual.mutants_detail = None;
        assert_eq!(actual, expected);
    }

    #[test]
    fn every_moment_counts_for_the_stage_entered_last() {
        let mut clock = StageClock::start();
        let at = |ms| clock.entered + Duration::from_millis(ms);
        let steps = [
            (Stage::Build, at(10)),
            (Stage::Baseline, at(210)),
            (Stage::Mutants, at(1_210)),
            (Stage::Audit, at(1_215)),
            // Back to a stage that was left.
            (Stage::Mutants, at(1_255)),
            (Stage::Report, at(2_255)),
        ];
        for (stage, now) in steps {
            clock.enter_at(stage, now);
        }
        assert_eq!(
            timings_of(&clock.spent),
            Timings {
                setup_seconds: 0.01,
                build_seconds: 0.2,
                baseline_seconds: 1.0,
                mutants_seconds: 1.005,
                audit_seconds: 0.04,
                total_seconds: 2.255,
                ..Timings::default()
            }
        );
    }

    #[test]
    fn rounded_stages_add_up_to_the_total() {
        let mut spent = [Duration::ZERO; Stage::Report as usize + 1];
        for (index, time) in spent.iter_mut().enumerate() {
            *time = Duration::from_micros(400 + 100 * index as u64);
        }
        let timings = timings_of(&spent);
        let value = serde_json::to_value(timings).unwrap();
        let stages = value.as_object().unwrap();
        assert_eq!(stages.len(), spent.len() + 1);
        let sum: f64 = stages
            .iter()
            .filter(|(name, _)| *name != "total_seconds")
            .map(|(_, seconds)| seconds.as_f64().unwrap())
            .sum();
        assert!((sum - timings.total_seconds).abs() < 1e-9, "{value}");
        assert_eq!(timings.setup_seconds, 0.0);
        assert_eq!(timings.report_seconds, 0.001);
    }
}
