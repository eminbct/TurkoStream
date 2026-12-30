use media_timeline::{Anchor, FitError, Timeline};

fn anchors(times: &[f64], rate: f64, offset: f64) -> Vec<Anchor> {
    times
        .iter()
        .map(|&source| Anchor {
            source,
            target: rate.mul_add(source, offset),
        })
        .collect()
}

fn near(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-9, "{actual} vs {expected}");
}

#[test]
fn identity_and_signed_offsets_are_bounded_in_both_clocks() {
    for offset in [0.0, 2.75, -3.5] {
        let mut p = anchors(&[10., 20., 30., 40.], 1., offset);
        p.reverse();
        p.push(p[0]);
        let m = Timeline::fit(&p, 0.02, 12.).unwrap();
        assert_eq!(m.evidence().matched, 4);
        assert_eq!(m.evidence().rejected, 0);
        near(m.evidence().max_error, 0.);
        near(m.rate(), 1.);
        near(m.offset(), offset);
        for t in [10., 22.375, 40.] {
            near(m.forward(t).unwrap(), t + offset);
            near(m.inverse(t + offset).unwrap(), t);
        }
        for t in [9.99, 40.01, f64::NAN, f64::INFINITY] {
            assert!(m.forward(t).is_none() && m.inverse(t + offset).is_none());
        }
    }
}

#[test]
fn pal_speedup_is_observed_from_matches_in_both_directions() {
    let pal = (24_000.0 / 1001.0) / 25.0;
    for rate in [pal, 1.0 / pal] {
        let p = anchors(&[100., 160., 220., 280., 340.], rate, 1.25);
        let m = Timeline::fit(&p, 0.04, 60.).unwrap();
        near(m.rate(), rate);
        near(m.offset(), 1.25);
        for t in [100., 101.001, 231.75, 340.] {
            let target = m.forward(t).unwrap();
            near(target, rate.mul_add(t, 1.25));
            near(m.inverse(target).unwrap(), t);
        }
    }
}

#[test]
fn jitter_prefers_offset_and_reports_worst_residual() {
    let mut p = anchors(&[0., 8., 16., 24.], 1., 3.);
    p[1].target += 0.02;
    p[2].target -= 0.01;
    let m = Timeline::fit(&p, 0.02, 9.).unwrap();
    near(m.rate(), 1.);
    near(m.offset(), 3.005);
    near(m.evidence().max_error, 0.015);
}

#[test]
fn noisy_drift_preserves_all_consistent_anchors() {
    let mut p = anchors(&[50., 60., 70., 80., 90.], 0.96, 1.);
    for (point, noise) in p.iter_mut().zip([0.035, -0.035, 0., -0.035, 0.035]) {
        point.target += noise;
    }
    let map = Timeline::fit(&p, 0.04, 10.).unwrap();
    near(map.rate(), 0.96);
    near(map.evidence().max_error, 0.035);
    assert_eq!(map.evidence().rejected, 0);
}

#[test]
fn a_small_drift_accumulates_over_two_hours() {
    let times: Vec<_> = (0..=120).map(|i| f64::from(i) * 60.).collect();
    let p = anchors(&times, 1.0005, 0.4);
    let m = Timeline::fit(&p, 0.04, 60.).unwrap();
    near(m.forward(7200.).unwrap(), 7204.);
    near(m.inverse(7204.).unwrap(), 7200.);
}

#[test]
fn single_bad_match_is_rejected_at_either_end_or_in_the_middle() {
    for i in 0..7 {
        let mut p = anchors(&[0., 10., 20., 30., 40., 50., 60.], 1., 1.);
        p[i].target += 35.;
        let m = Timeline::fit(&p, 0.02, 20.).unwrap();
        assert_eq!((m.evidence().matched, m.evidence().rejected), (6, 1));
        near(m.rate(), 1.);
        assert!(m.forward(p[i].source).is_none());
        assert!(m.inverse(p[i].source + 1.).is_none());
        if i > 0 {
            near(m.forward(p[i - 1].source).unwrap(), p[i - 1].target);
        }
        if i + 1 < p.len() {
            near(m.inverse(p[i + 1].target).unwrap(), p[i + 1].source);
        }
    }
}

#[test]
fn conflicting_matches_and_incompatible_edits_fail_closed() {
    let mut p = anchors(&[0., 10., 20., 30., 40., 50.], 1., 0.);
    p.push(Anchor {
        source: 10.,
        target: 13.,
    });
    assert_eq!(
        Timeline::fit(&p, 0.04, 20.).unwrap_err(),
        FitError::ConflictingEvidence
    );
    p.pop();
    for point in &mut p[3..] {
        point.target -= 5.;
    }
    assert_eq!(
        Timeline::fit(&p, 0.04, 20.).unwrap_err(),
        FitError::ConflictingEvidence
    );
    // Each cut can still be described by its own bounded map.
    let before = Timeline::fit(&p[..3], 0.04, 20.).unwrap();
    let after = Timeline::fit(&p[3..], 0.04, 20.).unwrap();
    assert!(before.forward(25.).is_none() && after.forward(25.).is_none());
    near(after.offset(), -5.);
}

#[test]
fn sparse_or_duplicated_evidence_cannot_verify_an_interval() {
    let p = anchors(&[0., 0., 100., 100.], 0.96, 3.);
    for n in 0..=4 {
        assert_eq!(
            Timeline::fit(&p[..n], 0.03, 100.).unwrap_err(),
            FitError::InsufficientEvidence
        );
    }
    let p = anchors(&[0., 0.01, 0.02], 1., 0.);
    assert_eq!(
        Timeline::fit(&p, 0.03, 10.).unwrap_err(),
        FitError::InsufficientEvidence
    );
    let p = anchors(&[0., 5., 10., 170., 175., 180.], 1., 0.);
    assert_eq!(
        Timeline::fit(&p, 0.03, 10.).unwrap_err(),
        FitError::UnsupportedGap
    );
}

#[test]
fn a_step_at_one_end_is_not_evidence_of_tempo() {
    let p = [
        Anchor {
            source: 0.,
            target: 0.,
        },
        Anchor {
            source: 2.,
            target: 2.,
        },
        Anchor {
            source: 50.,
            target: 52.,
        },
    ];
    assert_eq!(
        Timeline::fit(&p, 0.05, 50.).unwrap_err(),
        FitError::ConflictingEvidence
    );
}

#[test]
fn invalid_times_limits_and_nonmonotonic_matches_fail() {
    let p = anchors(&[1., 2., 3.], 1., 0.);
    for invalid in [f64::NAN, f64::INFINITY, -1.] {
        for point in [
            Anchor {
                source: invalid,
                target: 2.,
            },
            Anchor {
                source: 2.,
                target: invalid,
            },
        ] {
            let mut bad = p.clone();
            bad[1] = point;
            assert_eq!(
                Timeline::fit(&bad, 0.01, 1.).unwrap_err(),
                FitError::InvalidInput
            );
        }
    }
    for limit in [f64::NAN, f64::INFINITY, 0., -1.] {
        assert_eq!(
            Timeline::fit(&p, limit, 1.).unwrap_err(),
            FitError::InvalidInput
        );
        assert_eq!(
            Timeline::fit(&p, 0.01, limit).unwrap_err(),
            FitError::InvalidInput
        );
    }
    let p = anchors(&[1., 2., 3.], -1., 4.);
    assert_eq!(
        Timeline::fit(&p, 0.01, 1.).unwrap_err(),
        FitError::ConflictingEvidence
    );
}
