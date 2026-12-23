use super::*;
use crate::telemetry::event::AskChoice;

fn screen(name: &str) -> Vec<String> {
    let path = format!(
        "{}/tests/fixtures/agy/question-{name}.txt",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn asked(text: &str, options: &[&str]) -> AskQuestion {
    AskQuestion {
        text: text.to_owned(),
        options: options
            .iter()
            .map(|label| AskChoice {
                label: (*label).to_owned(),
                detail: None,
            })
            .collect(),
        ..AskQuestion::default()
    }
}

const DRINK: &str = "Which drink should the office order for the long quarterly planning meeting \
                     that runs through the whole afternoon next Thursday, given that the kitchen \
                     is closed?";

#[test]
fn a_wrapped_question_is_read_whole_and_matched_to_what_was_asked() {
    let dialog = Dialog::on(&screen("wrapped")).unwrap();
    assert_eq!((dialog.at, dialog.of, dialog.cursor), (1, 2, Some(0)));
    assert!(!dialog.on_write_in());
    let drink = asked(
        DRINK,
        &["Tea", "Coffee", "Sparkling water with a slice of lemon"],
    );
    let snacks = asked("Which snacks?", &["Nuts", "Fruit", "Cake"]);
    let both = [drink.clone(), snacks.clone()];
    assert!(dialog.shows(&both, 0));
    assert!(!dialog.shows(&both, 1), "another question");
    assert!(!dialog.shows(&both[..1], 0), "another count");
    let reordered = asked(
        DRINK,
        &["Coffee", "Tea", "Sparkling water with a slice of lemon"],
    );
    assert!(!dialog.shows(&[reordered, snacks.clone()], 0));
    let other = asked("Which drink?", &["Tea", "Coffee", "Water"]);
    assert!(!dialog.shows(&[other, snacks], 0));

    let mut long = drink;
    long.text = format!("{}\u{2026}", &DRINK[..60]);
    assert!(dialog.shows(&[long, both[1].clone()], 0), "a cut question");
}

#[test]
fn ticks_and_the_write_in_line_are_read_apart() {
    let dialog = Dialog::on(&screen("ticked")).unwrap();
    let ticks: Vec<_> = dialog.options.iter().map(|o| o.ticked).collect();
    assert_eq!(ticks, [Some(true), Some(false), Some(true)]);
    assert_eq!((dialog.at, dialog.of, dialog.cursor), (2, 2, Some(2)));
    assert_eq!(dialog.written, None);

    let long = asked(
        "Which of these long release strategies should we follow for the hub?",
        &[
            "Ship everything on Friday evening together with the docs",
            "Wait until the new year",
        ],
    );
    let menu = Dialog::on(&screen("narrow")).unwrap();
    assert!(menu.shows(std::slice::from_ref(&long), 0));
    assert_eq!(menu.written, None);
    let dialog = Dialog::on(&screen("write-in-narrow")).unwrap();
    assert!(dialog.shows(&[long], 0) && dialog.on_write_in());
    assert_eq!(
        dialog.written.as_deref(),
        Some(squash("Neither, wait for the second review to finish and then decide").as_str())
    );
}

#[test]
fn an_earlier_pick_is_seen_when_the_operator_went_back_to_a_question() {
    let mut rows = screen("wrapped");
    assert!(Dialog::on(&rows).unwrap().untouched());
    let tea = rows.iter().position(|r| r == "> 1. Tea").unwrap();
    rows[tea] = "> 1. ✓ Tea".to_owned();
    let dialog = Dialog::on(&rows).unwrap();
    assert_eq!(dialog.options[0].label, "Tea");
    assert!(!dialog.untouched(), "skipping would keep the pick");
}

#[test]
fn a_screen_that_is_not_the_whole_dialog_is_no_dialog() {
    let rows = screen("wrapped");
    let footer = rows.iter().position(|r| r.contains("↑/↓")).unwrap();
    assert_eq!(Dialog::on(&rows[..footer]), None, "still drawing");
    let title = rows.iter().position(|r| r == "Question").unwrap();
    assert_eq!(Dialog::on(&rows[title + 1..]), None, "no title");
    assert_eq!(Dialog::on(&[]), None);
    let quoted: Vec<String> = ["Question 1/1: tea?", "> 1. Tea", "  2. Coffee", "  ↑/↓ x"]
        .map(str::to_owned)
        .into();
    assert_eq!(Dialog::on(&quoted), None, "the same words in a reply");
}
