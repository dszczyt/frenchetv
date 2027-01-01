//! Its own test binary because `set_app_dir` is process-global.

use frenchetv_core::{last_channel, paths};

#[test]
fn the_last_channel_is_remembered_per_operator() {
    let dir = tempfile::tempdir().unwrap();
    // Not created yet, as on a first launch.
    paths::set_app_dir(dir.path().join("files"));

    assert_eq!(last_channel::load("orange"), None);

    last_channel::save("orange", "livetv_tf1");
    last_channel::save("orange", "livetv_arte");
    assert_eq!(last_channel::load("orange").as_deref(), Some("livetv_arte"));

    assert_eq!(
        last_channel::load("bouygues"),
        None,
        "another operator's channel must not be offered"
    );
}
