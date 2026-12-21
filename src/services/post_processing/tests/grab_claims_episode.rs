//! `grab_claims_episode`: keeps a single-episode grab from importing
//! stranger episodes when the walk is given SAB's shared complete folder.
//! A batch, a routed file, or an empty episode list (older grabs) claims
//! everything. Don't tighten the empty case: those grabs would stop
//! importing.

use crate::services::post_processing::grab_claims_episode;

#[test]
fn strict_match_when_grab_has_explicit_episode_list() {
    assert!(
        grab_claims_episode(false, false, &[1156], 1156),
        "grab claims its own episode"
    );
    assert!(
        !grab_claims_episode(false, false, &[1156], 1154),
        "grab does NOT claim a stranger episode"
    );
}

#[test]
fn batch_grab_claims_anything() {
    assert!(grab_claims_episode(true, false, &[], 1));
    assert!(grab_claims_episode(true, false, &[], 99));
    assert!(grab_claims_episode(true, false, &[1, 2, 3], 999));
}

#[test]
fn route_covered_file_claims_through_route() {
    // Route presence alone is enough. The route's own episode list is
    // checked elsewhere.
    assert!(grab_claims_episode(false, true, &[1156], 9999));
}

#[test]
fn empty_episode_numbers_permits_everything_legacy_back_compat() {
    assert!(grab_claims_episode(false, false, &[], 1));
    assert!(grab_claims_episode(false, false, &[], 1156));
    assert!(grab_claims_episode(false, false, &[], 99999));
}

#[test]
fn precedence_holds_when_multiple_permissive_signals_apply() {
    assert!(grab_claims_episode(true, true, &[], 1));
    assert!(grab_claims_episode(true, true, &[1], 1));
}
