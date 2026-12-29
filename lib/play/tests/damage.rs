//! What a listener is told of a damaged film, and what of it still plays.

#![cfg(all(feature = "pipewire", feature = "video"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::disallowed_methods)]

use std::path::Path;
use std::time::{Duration, Instant};

use profluens_pipewire::OutConfig;
use profluens_play::{AudioTarget, Player, PlayerConfig, PlayerEvent};

struct Heard {
    warnings: Vec<String>,
    errors: Vec<String>,
    over: bool,
    /// Where the player stood at the end, in ms.
    at: u64,
}

fn play(path: &Path) -> Heard {
    let config = PlayerConfig {
        audio: AudioTarget::Capture(OutConfig::default()),
        use_hardware_decode: false,
        ..PlayerConfig::default()
    };
    let mut player = Player::open_file(path, config).unwrap();
    let mut renderer = player.take_capture_renderer().expect("sound");
    let mut heard = Heard { warnings: Vec::new(), errors: Vec::new(), over: false, at: 0 };
    let mut block = [0.0f32; 960];
    let begun = Instant::now();
    while !heard.over && begun.elapsed() < Duration::from_secs(20) {
        renderer.render(&mut block);
        std::thread::sleep(Duration::from_millis(10));
        while let Some(event) = player.poll_event() {
            match event {
                PlayerEvent::Warning { error, .. } => heard.warnings.push(error.to_string()),
                PlayerEvent::Error(error) => heard.errors.push(error.to_string()),
                PlayerEvent::Eos => heard.over = true,
                _ => {}
            }
        }
    }
    heard.at = player.position().nanos().unwrap_or(0) / 1_000_000;
    heard
}

/// The second of three fragments is junk. It is told once and the third is played.
#[test]
fn a_damaged_fragment_is_told_and_the_film_plays_to_its_end() {
    let fixture = "../../plugins/containers/tests/fixtures/mp4/frag/frag_av.mp4";
    let mut film = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(fixture)).unwrap();
    let moofs: Vec<usize> =
        film.windows(4).enumerate().filter(|(_, kind)| kind == b"moof").map(|(at, _)| at).collect();
    assert_eq!(moofs.len(), 3);
    film[moofs[1] - 4..moofs[1] + 196].fill(0xFF);
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("junk_fragment.mp4");
    std::fs::write(&path, film).unwrap();
    let heard = play(&path);
    assert!(heard.over && heard.errors.is_empty(), "{:?}", heard.errors);
    assert_eq!(heard.warnings.len(), 1, "{:?}", heard.warnings);
    assert!(heard.warnings[0].contains("malformed box"), "{:?}", heard.warnings);
    assert!(heard.at > 2_900, "the third fragment ends at 3133 ms, not {}", heard.at);
}
