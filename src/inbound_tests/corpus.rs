//! Every command, alias and misspelling, and what the bot answers to it: `!kk …` from an admin
//! in their direct chat and from others in the house room, `!kummerkasten` there, and in a
//! resident's chat `menu`, `help` and the rest (handed over as the pipeline hands a decrypted
//! message over: in the test a message in the clear does not reach her chat). Taken from the
//! bot's answers before the commands went through the shared table. Every text is made up.

use mxbot_common::{
    command::Parsed,
    dispatch::{Call, Command, Event, Origin, Part, Said},
    matrix_sdk::ruma::{
        events::room::message::RoomMessageEventContent, MilliSecondsSinceUnixEpoch,
    },
};

use super::*;

/// A digit, weekday or month, and how far away the plenum is: what changes from one day to the
/// next. The day before the plenum the menu says "tomorrow" and on its day "today".
fn steady(text: &str) -> String {
    let mut text: String = text
        .chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .collect();
    for word in [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
        "January",
        "February",
        "March",
        "April",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
        "Mon",
        "Tue",
        "Wed",
        "Thu",
        "Fri",
        "Sat",
        "Sun",
        "Jan",
        "Feb",
        "Mar",
        "Apr",
        "May",
        "Jun",
        "Jul",
        "Aug",
        "Sep",
        "Oct",
        "Nov",
        "Dec",
    ] {
        text = text.replace(word, "~");
    }
    for when in ["· today", "· tomorrow", "· in # weeks"] {
        text = text.replace(when, "· in # days");
    }
    text
}

/// What the bot sent: `<room> <what>`, a message whole (its lines joined by ⏎) while short.
async fn what_was_sent(bench: &Bench) -> String {
    bench.server.settle().await;
    let all = bench.server.sent().await;
    let mut looked = bench.looked.lock().unwrap();
    let new: Vec<String> = all[*looked..]
        .iter()
        .map(|sent| match sent.event_type.as_str() {
            "m.room.message" if sent.body().len() <= 400 => format!(
                "{} say {}",
                label(&sent.room),
                sent.body().replace('\n', "⏎")
            ),
            "m.room.message" => format!(
                "{} say {} ({} lines)",
                label(&sent.room),
                sent.first_line(),
                sent.body().lines().count()
            ),
            _ => describe(sent),
        })
        .map(|line| steady(&line))
        .collect();
    *looked = all.len();
    new.join(" | ")
}

/// The bodies an admin sends in their direct chat.
const ADMIN_BODIES: &[&str] = &[
    "!kk",
    "!kk help",
    "!KK help",
    "!Kk help",
    "!kk HELP",
    "  !kk   help  ",
    "!kk\thelp",
    "!kk help all",
    "!kk rooms",
    "!kk rooms extra",
    "!kk rooms add",
    "!kk rooms remove",
    "!kk entry",
    "!kk entry !nowhere:example.org",
    "!kk plenums",
    "!kk plenum",
    "!kk plenum complete",
    "!kk round",
    "!kk round now",
    "!kk topics",
    "!kk locations",
    "!kk problems",
    "!kk topic",
    "!kk topic add",
    "!kk location retire nowhere",
    "!kk problem add",
    "!kk surveys",
    "!kk survey",
    "!kk survey nothing export",
    "!kk survey nothing\nexport",
    "!kk checkin",
    "!kk checkins",
    "!kk results",
    "!kk results 99",
    "!kk metric",
    "!kk metrics",
    "!kk idea",
    "!kk ideas",
    "!kk measure",
    "!kk measures",
    "!kk summary",
    "!kk bogus",
    "!kk bogus words here",
    "!kkk round",
    "!kk-round",
    "!kk round\n!kk topics",
    "!kk round\n!kk bogus\n!kk topics",
    "!kk topics\nsome wrapped words\n\n  !KK locations",
    "!kk round\n!kk round\n!kk round\n!kk round\n!kk round\n!kk round\n!kk round\n!kk round",
    "Hello\n!kk round",
    "!kummerkasten",
    "!menu",
    "menu",
    "!admin",
];

/// The bodies sent in the house room, by a resident and by an admin.
const ROOM_BODIES: &[&str] = &[
    "!kummerkasten",
    "!KUMMERKASTEN",
    "  !kummerkasten  ",
    "!kummerkasten please",
    "!kummerkasten\nplease",
    "kummerkasten",
    "!kummer",
    "!kk round",
    "!kk help",
    "!KK",
    "!menu",
    "menu",
    "help",
    "The bins were full again",
];

/// The bodies a resident sends in her chat (from its menu on), and someone else there.
const CHAT_BODIES: &[&str] = &[
    "menu",
    "Menu",
    "MENU",
    "  menu  ",
    "!menu",
    "!MENU",
    "!start",
    "start",
    "!Start",
    "menu please",
    "! menu",
    "help",
    "Help",
    "hilfe",
    "!help",
    "!HILFE",
    "help me with the dishes",
    "helpful",
    "?",
    "!kk round",
    "!KK help",
    "!kk",
    "!kkk",
    "!kummerkasten",
    "The stairs light is broken",
    "menu",
];

/// What the pipeline makes of `body` with the bot's table: its commands, if it is one.
fn read(body: &str) -> Option<(Call, String, Vec<Part>)> {
    let table = crate::admin::COMMANDS;
    let mut parts = Vec::new();
    for (n, text) in table.split(body).into_iter().enumerate() {
        let call = match table.parse_as(&text, || false) {
            Parsed::Run(run) => Call::Run {
                spec: run.spec,
                word: run.word.to_owned(),
                rest: run.rest.to_owned(),
            },
            Parsed::Refused(spec) => Call::Refused(spec),
            Parsed::Unknown(word) => Call::Unknown(word.to_owned()),
            Parsed::NotOurs if n == 0 => return None,
            Parsed::NotOurs => continue,
        };
        parts.push(Part {
            call,
            text: text.into_owned(),
        });
    }
    let mut parts = parts.into_iter();
    let first = parts.next()?;
    Some((first.call, first.text, parts.collect()))
}

/// One message as the pipeline hands it over once decrypted: a command of the bot's table to
/// `on_command`, the rest to `on_message`.
async fn hand_over(bench: &Bench, n: usize, room_id: &str, sender: &str, body: &str) {
    let event = Event {
        room: bench.bot.client.get_room(room(room_id)).unwrap(),
        event_id: OwnedEventId::try_from(format!("$k{n}")).unwrap(),
        sender: user(sender).to_owned(),
        sent_at: MilliSecondsSinceUnixEpoch::now(),
        encryption: None,
        origin: Origin::Live,
        console: false,
        raw: from(room_id, sender).text_msg(body).into_raw_sync(),
    };
    let said = Said {
        content: RoomMessageEventContent::text_plain(body),
        body: body.to_owned(),
    };
    match read(body) {
        Some((call, text, more)) => {
            let command = Command {
                call,
                said,
                text,
                more,
            };
            crate::on_command(&bench.kk, &event, &command).await
        }
        None => crate::on_message(&bench.kk, &event, &said).await,
    };
}

#[tokio::test]
async fn every_command_and_its_misspellings_get_the_same_answer() {
    let bench = kummerkasten_bot_reading_her_chat().await;
    let mut seen = Vec::new();
    let mut n = 0;
    for body in ADMIN_BODIES {
        n += 1;
        bench
            .deliver(
                ADMIN_DM,
                vec![from(ADMIN_DM, ADMIN)
                    .text_msg(*body)
                    .event_id(OwnedEventId::try_from(format!("$k{n}")).unwrap())
                    .into_raw_sync()],
            )
            .await;
        seen.push(format!(
            "admin admin-dm {body:?} => {}",
            what_was_sent(&bench).await
        ));
    }
    for body in ROOM_BODIES {
        for (who, sender) in [("resident", ALICE), ("admin", ADMIN)] {
            n += 1;
            bench
                .deliver(
                    HOUSE,
                    vec![from(HOUSE, sender)
                        .text_msg(*body)
                        .event_id(OwnedEventId::try_from(format!("$k{n}")).unwrap())
                        .into_raw_sync()],
                )
                .await;
            seen.push(format!(
                "{who} house {body:?} => {}",
                what_was_sent(&bench).await
            ));
        }
    }
    for body in CHAT_BODIES {
        for (who, sender) in [("resident", ALICE), ("admin", ADMIN)] {
            n += 1;
            hand_over(&bench, n, CHAT, sender, body).await;
            seen.push(format!(
                "{who} chat {body:?} => {}",
                what_was_sent(&bench).await
            ));
        }
    }
    if seen != EXPECTED {
        for line in &seen {
            println!("CORPUS|{line}");
        }
    }
    assert_eq!(seen, EXPECTED);
}

const EXPECTED: &[&str] = &[
    r##"admin admin-dm "!kk" => admin-dm say 📮 Kummerkasten admin (## lines)"##,
    r##"admin admin-dm "!kk help" => admin-dm say 📮 Kummerkasten admin (## lines)"##,
    r##"admin admin-dm "!KK help" => admin-dm say 📮 Kummerkasten admin (## lines)"##,
    r##"admin admin-dm "!Kk help" => admin-dm say 📮 Kummerkasten admin (## lines)"##,
    r##"admin admin-dm "!kk HELP" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "  !kk   help  " => admin-dm say 📮 Kummerkasten admin (## lines)"##,
    r##"admin admin-dm "!kk\thelp" => admin-dm say 📮 Kummerkasten admin (## lines)"##,
    r##"admin admin-dm "!kk help all" => admin-dm say 📮 Kummerkasten admin (## lines)"##,
    r##"admin admin-dm "!kk rooms" => admin-dm say 🔐 Authorized rooms⏎• House !house:example.org"##,
    r##"admin admin-dm "!kk rooms extra" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk rooms add" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk rooms remove" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk entry" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk entry !nowhere:example.org" => admin-dm say 😕 Authorize the room first: !kk rooms add !nowhere:example.org"##,
    r##"admin admin-dm "!kk plenums" => admin-dm say 🗓️ Plenums (## lines)"##,
    r##"admin admin-dm "!kk plenum" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk plenum complete" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk round" => admin-dm say 🌱 Round ## · for plenum ## on ~, # ~ · ##:##⏎💬 # submission(s), # to be deleted after it"##,
    r##"admin admin-dm "!kk round now" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk topics" => admin-dm say 🗂️ Topics (## lines)"##,
    r##"admin admin-dm "!kk locations" => admin-dm say 📍 Locations⏎floor.#: #️⃣ #st floor⏎floor.#: #️⃣ #nd floor⏎floor.#: #️⃣ #rd floor⏎floor.#: #️⃣ #th floor⏎kitchens: 🍳 Kitchens⏎    kitchen.#: 🍳 Kitchen #⏎    kitchen.#: 🍳 Kitchen #⏎    kitchen.#: 🍳 Kitchen #⏎    kitchen.#: 🍳 Kitchen #⏎garden: 🌳 Garden⏎basement: ⬇️ Basement⏎house: 🏠 Whole house⏎other: ✏️ Other"##,
    r##"admin admin-dm "!kk problems" => admin-dm say ⚠️ Canonical problems (# lines)"##,
    r##"admin admin-dm "!kk topic" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk topic add" => admin-dm say 😕 See !kk help for the catalog commands."##,
    r##"admin admin-dm "!kk location retire nowhere" => admin-dm say 😕 There is no location «nowhere»."##,
    r##"admin admin-dm "!kk problem add" => admin-dm say 😕 See !kk help for the catalog commands."##,
    r##"admin admin-dm "!kk surveys" => admin-dm say 📊 Check-in templates (## lines)"##,
    r##"admin admin-dm "!kk survey" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk survey nothing export" => admin-dm say 😕 There's no check-in template «nothing» (!kk surveys)."##,
    r##"admin admin-dm "!kk survey nothing\nexport" => admin-dm say 😕 There's no check-in template «nothing» (!kk surveys)."##,
    r##"admin admin-dm "!kk checkin" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk checkins" => admin-dm say 📊 No check-ins yet. !kk checkin start cleaning"##,
    r##"admin admin-dm "!kk results" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk results 99" => admin-dm say 😕 There's no check-in ###. See !kk checkins."##,
    r##"admin admin-dm "!kk metric" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk metrics" => admin-dm say 🧠 Canonical metrics⏎cleaning.overall_satisfaction: How well cleaning works overall (#–#) · cleaning⏎cleaning.problems_experienced: Which cleaning problems people noticed · cleaning"##,
    r##"admin admin-dm "!kk idea" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk ideas" => admin-dm say 💡 No ideas yet."##,
    r##"admin admin-dm "!kk measure" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk measures" => admin-dm say 🧪 No measures yet. !kk measure add …"##,
    r##"admin admin-dm "!kk summary" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk bogus" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kk bogus words here" => admin-dm say 🤔 I don't know that one. (## lines)"##,
    r##"admin admin-dm "!kkk round" => "##,
    r##"admin admin-dm "!kk-round" => "##,
    r##"admin admin-dm "!kk round\n!kk topics" => admin-dm say #. !kk round (## lines)"##,
    r##"admin admin-dm "!kk round\n!kk bogus\n!kk topics" => admin-dm say #. !kk round⏎🌱 Round ## · for plenum ## on ~, # ~ · ##:##⏎💬 # submission(s), # to be deleted after it⏎⏎#. !kk bogus⏎😕 I don't know that one. See !kk help.⏎⏎⏸️ Stopped here. The # command(s) after it were not run. Fix this one, then send it and the rest again."##,
    r##"admin admin-dm "!kk topics\nsome wrapped words\n\n  !KK locations" => admin-dm say #. !kk topics some wrapped words⏎😕 I don't know that one. See !kk help.⏎⏎⏸️ Stopped here. The # command(s) after it were not run. Fix this one, then send it and the rest again."##,
    r##"admin admin-dm "!kk round\n!kk round\n!kk round\n!kk round\n!kk round\n!kk round\n!kk round\n!kk round" => admin-dm say ✅ All # commands ran."##,
    r##"admin admin-dm "Hello\n!kk round" => "##,
    r##"admin admin-dm "!kummerkasten" => "##,
    r##"admin admin-dm "!menu" => "##,
    r##"admin admin-dm "menu" => "##,
    r##"admin admin-dm "!admin" => admin-dm say 🛠️ test-bot admin⏎⏎📊 !admin status: health and trust⏎🔐 !admin verify: verify each other⏎⚙️ !admin settings: show settings⏎✏️ !admin set <key> <value>⏎↩️ !admin unset <key>: back to the config⏎🔁 !reset-trust <user>: allow one new verification⏎📱 !verify-device <user> <device>"##,
    r##"resident house "!kummerkasten" => chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-## | chat react 📊 on $sent-## | chat react 💡 on $sent-## | chat react 📈 on $sent-## | chat react 🔑 on $sent-## | chat react 🔐 on $sent-## | house react 📬 on $k##"##,
    r##"admin house "!kummerkasten" => "##,
    r##"resident house "!KUMMERKASTEN" => chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-## | chat react 📊 on $sent-## | chat react 💡 on $sent-## | chat react 📈 on $sent-## | chat react 🔑 on $sent-## | chat react 🔐 on $sent-## | house react 📬 on $k##"##,
    r##"admin house "!KUMMERKASTEN" => "##,
    r##"resident house "  !kummerkasten  " => chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-## | chat react 📊 on $sent-## | chat react 💡 on $sent-## | chat react 📈 on $sent-## | chat react 🔑 on $sent-## | chat react 🔐 on $sent-## | house react 📬 on $k##"##,
    r##"admin house "  !kummerkasten  " => "##,
    r##"resident house "!kummerkasten please" => "##,
    r##"admin house "!kummerkasten please" => "##,
    r##"resident house "!kummerkasten\nplease" => "##,
    r##"admin house "!kummerkasten\nplease" => "##,
    r##"resident house "kummerkasten" => "##,
    r##"admin house "kummerkasten" => "##,
    r##"resident house "!kummer" => "##,
    r##"admin house "!kummer" => "##,
    r##"resident house "!kk round" => "##,
    r##"admin house "!kk round" => "##,
    r##"resident house "!kk help" => "##,
    r##"admin house "!kk help" => "##,
    r##"resident house "!KK" => "##,
    r##"admin house "!KK" => "##,
    r##"resident house "!menu" => "##,
    r##"admin house "!menu" => "##,
    r##"resident house "menu" => "##,
    r##"admin house "menu" => "##,
    r##"resident house "help" => "##,
    r##"admin house "help" => "##,
    r##"resident house "The bins were full again" => "##,
    r##"admin house "The bins were full again" => "##,
    r##"resident chat "menu" => chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-## | chat react 📊 on $sent-## | chat react 💡 on $sent-## | chat react 📈 on $sent-## | chat react 🔑 on $sent-## | chat react 🔐 on $sent-##"##,
    r##"admin chat "menu" => "##,
    r##"resident chat "Menu" => chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-## | chat react 📊 on $sent-## | chat react 💡 on $sent-## | chat react 📈 on $sent-## | chat react 🔑 on $sent-## | chat react 🔐 on $sent-##"##,
    r##"admin chat "Menu" => "##,
    r##"resident chat "MENU" => chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-## | chat react 📊 on $sent-## | chat react 💡 on $sent-## | chat react 📈 on $sent-## | chat react 🔑 on $sent-## | chat react 🔐 on $sent-##"##,
    r##"admin chat "MENU" => "##,
    r##"resident chat "  menu  " => chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "  menu  " => "##,
    r##"resident chat "!menu" => chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "!menu" => "##,
    r##"resident chat "!MENU" => chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "!MENU" => "##,
    r##"resident chat "!start" => chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "!start" => "##,
    r##"resident chat "start" => chat say 🔄 The question had just changed, so I didn't use that.⏎👇 Here it is: please answer it again. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "start" => "##,
    r##"resident chat "!Start" => chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "!Start" => "##,
    r##"resident chat "menu please" => chat say 🔄 The question had just changed, so I didn't use that.⏎👇 Here it is: please answer it again. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "menu please" => "##,
    r##"resident chat "! menu" => chat say 🔄 The question had just changed, so I didn't use that.⏎👇 Here it is: please answer it again. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "! menu" => "##,
    r##"resident chat "help" => chat say ❓ How this chat works⏎⏎• Tap an emoji under my last message to choose. Where the choices are numbered, you can also type the number.⏎• ✍️ When I ask you to write, just send a message.⏎• ⬅️ goes back, ❌ cancels: nothing is saved until you confirm with ✅.⏎• 🏠 !menu starts over at the menu, any time.⏎• 🔐 Privacy in the menu says what is stored and for how long. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "help" => "##,
    r##"resident chat "Help" => chat say ❓ How this chat works⏎⏎• Tap an emoji under my last message to choose. Where the choices are numbered, you can also type the number.⏎• ✍️ When I ask you to write, just send a message.⏎• ⬅️ goes back, ❌ cancels: nothing is saved until you confirm with ✅.⏎• 🏠 !menu starts over at the menu, any time.⏎• 🔐 Privacy in the menu says what is stored and for how long. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "Help" => "##,
    r##"resident chat "hilfe" => chat say ❓ How this chat works⏎⏎• Tap an emoji under my last message to choose. Where the choices are numbered, you can also type the number.⏎• ✍️ When I ask you to write, just send a message.⏎• ⬅️ goes back, ❌ cancels: nothing is saved until you confirm with ✅.⏎• 🏠 !menu starts over at the menu, any time.⏎• 🔐 Privacy in the menu says what is stored and for how long. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "hilfe" => "##,
    r##"resident chat "!help" => chat say ❓ How this chat works⏎⏎• Tap an emoji under my last message to choose. Where the choices are numbered, you can also type the number.⏎• ✍️ When I ask you to write, just send a message.⏎• ⬅️ goes back, ❌ cancels: nothing is saved until you confirm with ✅.⏎• 🏠 !menu starts over at the menu, any time.⏎• 🔐 Privacy in the menu says what is stored and for how long. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "!help" => "##,
    r##"resident chat "!HILFE" => chat say ❓ How this chat works⏎⏎• Tap an emoji under my last message to choose. Where the choices are numbered, you can also type the number.⏎• ✍️ When I ask you to write, just send a message.⏎• ⬅️ goes back, ❌ cancels: nothing is saved until you confirm with ✅.⏎• 🏠 !menu starts over at the menu, any time.⏎• 🔐 Privacy in the menu says what is stored and for how long. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "!HILFE" => "##,
    r##"resident chat "help me with the dishes" => chat say 🔄 The question had just changed, so I didn't use that.⏎👇 Here it is: please answer it again. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "help me with the dishes" => "##,
    r##"resident chat "helpful" => chat say 🔄 The question had just changed, so I didn't use that.⏎👇 Here it is: please answer it again. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "helpful" => "##,
    r##"resident chat "?" => chat say 🔄 The question had just changed, so I didn't use that.⏎👇 Here it is: please answer it again. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "?" => "##,
    r##"resident chat "!kk round" => chat say 🔒 !kk is for admins, in their verified direct chat with me."##,
    r##"admin chat "!kk round" => chat say 🔒 !kk is for admins, in their verified direct chat with me."##,
    r##"resident chat "!KK help" => chat say 🔒 !kk is for admins, in their verified direct chat with me."##,
    r##"admin chat "!KK help" => chat say 🔒 !kk is for admins, in their verified direct chat with me."##,
    r##"resident chat "!kk" => chat say 🔒 !kk is for admins, in their verified direct chat with me."##,
    r##"admin chat "!kk" => chat say 🔒 !kk is for admins, in their verified direct chat with me."##,
    r##"resident chat "!kkk" => chat say 🔄 The question had just changed, so I didn't use that.⏎👇 Here it is: please answer it again. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "!kkk" => "##,
    r##"resident chat "!kummerkasten" => chat say 🔄 The question had just changed, so I didn't use that.⏎👇 Here it is: please answer it again. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "!kummerkasten" => "##,
    r##"resident chat "The stairs light is broken" => chat say 🔄 The question had just changed, so I didn't use that.⏎👇 Here it is: please answer it again. | chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "The stairs light is broken" => "##,
    r##"resident chat "menu" => chat say 📮 Kummerkasten⏎🗓️ Next plenum: ~, # ~ · ##:## · in # days⏎⏎What would you like to do? 🌱⏎⏎📝 Share something⏎📊 Check-ins⏎💡 Ideas⏎📈 Results⏎🔑 Manage submission⏎🔐 Privacy⏎⏎❓ !help · 🏠 !menu anytime | chat react 📝 on $sent-### | chat react 📊 on $sent-### | chat react 💡 on $sent-### | chat react 📈 on $sent-### | chat react 🔑 on $sent-### | chat react 🔐 on $sent-###"##,
    r##"admin chat "menu" => "##,
];
