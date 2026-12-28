//! Measures the connection over a simulated bad network: far away, limited, and
//! losing packets. Run one with:
//! `cargo test -- --ignored --nocapture simulated`

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use str0m::Candidate;

use crate::files::{FileEvent, FileMessage, Files, Rule};
use crate::net::{Link, LinkEvent, MAX_BITRATE, Options, Setup, use_precise_timers};
use crate::pairing::Role;
use crate::protocol::{decode, encode};
use crate::room::Room;
use crate::server::Server;

#[derive(Clone, Copy)]
struct Path {
    one_way: Duration,
    bits_per_second: u64,
    /// How much the router holds before it drops packets, as time.
    buffer: Duration,
    /// Lost packets per 10,000.
    loss: u64,
}

/// Carries packets one way, like a long cable with a slow router at its start.
fn carry(path: Path, from: UdpSocket, sender: SocketAddr, to: UdpSocket, receiver: SocketAddr) {
    let (queue, waiting) = channel::<(Instant, Vec<u8>)>();
    std::thread::spawn(move || {
        while let Ok((at, packet)) = waiting.recv() {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let _ = to.send_to(&packet, receiver);
        }
    });
    std::thread::spawn(move || {
        let mut buffer = [0; 2048];
        let mut free_at = Instant::now();
        let mut random = 12345_u64;
        from.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        loop {
            let (len, source) = match from.recv_from(&mut buffer) {
                Ok(packet) => packet,
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(_) => return,
            };
            if source != sender {
                continue;
            }
            let now = Instant::now();
            random = random
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let start = free_at.max(now);
            if (random >> 33) % 10_000 < path.loss || start - now > path.buffer {
                continue;
            }
            free_at =
                start + Duration::from_secs_f64(len as f64 * 8.0 / path.bits_per_second as f64);
            if queue
                .send((free_at + path.one_way, buffer[..len].to_vec()))
                .is_err()
            {
                return;
            }
        }
    });
}

/// A server on this PC, as if it were far away: a TCP connection to the returned
/// port goes there, over half of `path` in each direction.
fn tunnel(path: Path, server: SocketAddr) -> u16 {
    let entrance = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = entrance.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for near in entrance.incoming() {
            let near = near.unwrap();
            let far = TcpStream::connect(server).unwrap();
            for (from, to) in [(&near, &far), (&far, &near)] {
                pump(path, from.try_clone().unwrap(), to.try_clone().unwrap());
            }
        }
    });
    port
}

/// How long it takes to get a lost packet again. It's kept at Cloudflare's nearest
/// location, not at the other PC.
const REPAIR: Duration = Duration::from_millis(30);

/// TCP never loses anything, but a lost packet holds up everything behind it.
fn pump(path: Path, mut from: TcpStream, mut to: TcpStream) {
    to.set_nodelay(true).unwrap();
    // What the network holds before the sender notices that it's full.
    let held = path.bits_per_second as f64 / 8.0 * path.buffer.as_secs_f64();
    let _ = socket2::SockRef::from(&from).set_recv_buffer_size(held as usize);
    let (queue, waiting) = channel::<(Instant, Vec<u8>)>();
    std::thread::spawn(move || {
        while let Ok((at, data)) = waiting.recv() {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            if to.write_all(&data).is_err() {
                break;
            }
        }
        let _ = to.shutdown(std::net::Shutdown::Both);
    });
    std::thread::spawn(move || {
        let mut buffer = [0; 1200];
        let (mut free_at, mut arrives) = (Instant::now(), Instant::now());
        let mut random = 12345_u64;
        while let Ok(len @ 1..) = from.read(&mut buffer) {
            random = random
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let time = Duration::from_secs_f64(len as f64 * 8.0 / path.bits_per_second as f64);
            free_at = free_at.max(Instant::now()) + time;
            // Windows can't sleep for less than about half a millisecond.
            let ahead = free_at.saturating_duration_since(Instant::now());
            if ahead > Duration::from_millis(1) {
                std::thread::sleep(ahead);
            }
            let mut at = free_at + path.one_way / 2;
            if (random >> 33) % 10_000 < path.loss {
                at += REPAIR;
            }
            arrives = arrives.max(at);
            if queue.send((arrives, buffer[..len].to_vec())).is_err() {
                return;
            }
        }
    });
}

/// Takes the real addresses out of an offer or answer, and returns the first one.
fn hide_addresses(setup: Setup) -> (Setup, SocketAddr) {
    let mut json = serde_json::to_value(&setup).unwrap();
    let body = json.as_object_mut().unwrap().values_mut().next().unwrap();
    let sdp = body["sdp"].as_str().unwrap().to_owned();
    let address = sdp
        .lines()
        .filter_map(|line| line.strip_prefix("a=candidate:"))
        .filter_map(|line| {
            let mut words = line.split(' ').skip(4);
            format!("{}:{}", words.next()?, words.next()?)
                .parse::<SocketAddr>()
                .ok()
        })
        .find(SocketAddr::is_ipv4)
        .expect("a local address");
    let kept: String = sdp
        .lines()
        .filter(|line| !line.starts_with("a=candidate:"))
        .map(|line| format!("{line}\r\n"))
        .collect();
    body["sdp"] = kept.into();
    (serde_json::from_value(json).unwrap(), address)
}

struct Results {
    /// How much later than the distance alone explains, for each frame shown.
    extra: Vec<Duration>,
    pings: Vec<Duration>,
    frozen: Duration,
    keyframes: u32,
    megabits: f64,
    file_megabits: f64,
}

/// Comes before a message about files, to tell it from a ping.
const FILES: &[u8] = &[7; 16];

/// One side of a file transfer over `link`.
fn files(link: &Link, name: &str) -> Files {
    let link = link.clone();
    let line = link.clone();
    let is_fast = move || line.has_fast_files() && !line.is_near();
    Files::start(sim_folder(name), Rule::Accept, is_fast, move |event| {
        let pack = |message: &FileMessage| [FILES, &encode(message)].concat();
        match event {
            FileEvent::Message(message) => link.send_control(pack(&message)),
            FileEvent::FastMessage(message) => link.send_file(pack(&message)),
            _ => {}
        }
    })
}

fn sim_folder(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("popdesk-sim-{}-{name}", std::process::id()))
}

/// Streams for a while, the way `host` and `viewer` do, with made-up frames. A file
/// can go along with the video, or against it.
fn stream(
    path: Path,
    room: Option<Room>,
    seconds: u64,
    name: &str,
    file_from: Option<Role>,
) -> Results {
    use_precise_timers();
    let start = |role| -> (Link, Receiver<LinkEvent>) {
        let (sender, events) = channel();
        let options = Options {
            role,
            servers: Vec::new(),
            room: room.clone(),
            relay_only: room.is_some(),
        };
        let link = Link::start(options, move |event| {
            let _ = sender.send(event);
        });
        (link, events)
    };
    let (viewer, viewer_events) = start(Role::Viewer);
    let (host, host_events) = start(Role::Host);
    let next_setup = |events: &Receiver<LinkEvent>| loop {
        if let LinkEvent::Setup(setup) = events.recv_timeout(Duration::from_secs(5)).unwrap() {
            return setup;
        }
    };
    // Passes on everything before the offer or answer.
    let next_setup = |events: &Receiver<LinkEvent>, to: &Link| loop {
        match next_setup(events) {
            setup @ (Setup::Offer(_) | Setup::Answer(_)) => return setup,
            setup => to.setup(setup),
        }
    };
    if room.is_some() {
        host.setup(next_setup(&viewer_events, &host));
        viewer.setup(next_setup(&host_events, &viewer));
    } else {
        let (offer, viewer_at) = hide_addresses(next_setup(&viewer_events, &host));
        host.setup(offer);
        let (answer, host_at) = hide_addresses(next_setup(&host_events, &viewer));
        viewer.setup(answer);

        // Each PC only ever sees the simulated network's address.
        let near_viewer = UdpSocket::bind((viewer_at.ip(), 0)).unwrap();
        let near_host = UdpSocket::bind((host_at.ip(), 0)).unwrap();
        for (link, socket) in [(&viewer, &near_viewer), (&host, &near_host)] {
            let candidate = Candidate::host(socket.local_addr().unwrap(), "udp").unwrap();
            link.setup(Setup::Candidate(candidate.to_sdp_string()));
        }
        let copy = |socket: &UdpSocket| socket.try_clone().unwrap();
        carry(
            path,
            copy(&near_host),
            host_at,
            copy(&near_viewer),
            viewer_at,
        );
        let back = Path {
            bits_per_second: 50_000_000,
            ..path
        };
        carry(back, near_viewer, viewer_at, near_host, host_at);
    }

    let epoch = Instant::now();
    let mut results = Results {
        extra: Vec::new(),
        pings: Vec::new(),
        frozen: Duration::ZERO,
        keyframes: 0,
        megabits: 0.0,
        file_megabits: 0.0,
    };
    while !(host.has_fast_files() && viewer.has_fast_files()) {
        assert!(epoch.elapsed() < Duration::from_secs(5), "no fast files");
        std::thread::sleep(Duration::from_millis(1));
    }
    let (host_files, viewer_files) = (files(&host, name), files(&viewer, name));
    let sender = match file_from {
        Some(Role::Host) => Some(&host_files),
        Some(Role::Viewer) => Some(&viewer_files),
        None => None,
    };
    let (mut confirmed, mut confirmed_early) = (0_u64, None);
    let (mut started, mut bitrate, mut wants_keyframe) = (None::<Instant>, 4_000_000_u64, true);
    let (mut next_frame, mut next_ping, mut frame) = (epoch, epoch, 0_u32);
    let mut next_mouse = epoch;
    let mut broken_since: Option<Instant> = None;
    let mut asked = epoch;
    let mut sizes = VecDeque::new();
    loop {
        let now = Instant::now();
        assert!(
            now - epoch < Duration::from_secs(seconds + 15),
            "never connected"
        );
        if started.is_some_and(|at| now - at > Duration::from_secs(seconds)) {
            break;
        }
        while let Ok(event) = host_events.try_recv() {
            match event {
                LinkEvent::Connected => {
                    started = Some(now);
                    next_frame = now;
                    if let Some(sender) = sender {
                        let folder = sim_folder(name);
                        std::fs::create_dir_all(&folder).unwrap();
                        let big = folder.join("big.bin");
                        let file = std::fs::File::create(&big).unwrap();
                        file.set_len(300_000_000).unwrap();
                        sender.send(vec![big]);
                    }
                }
                LinkEvent::Bitrate(bits) => {
                    bitrate = bits.clamp(300_000, MAX_BITRATE);
                    host_files.set_video_rate(bits);
                }
                LinkEvent::KeyframeWanted => wants_keyframe = true,
                LinkEvent::Control(data) => match data.strip_prefix(FILES) {
                    Some(message) => {
                        let message = decode(message).unwrap();
                        if let FileMessage::Written { total, .. } = message {
                            confirmed = total;
                        }
                        host_files.receive(message);
                    }
                    None => host.send_small(data),
                },
                LinkEvent::Closed(reason) => panic!("host closed: {reason}"),
                _ => {}
            }
        }
        // The first seconds are for finding the right speed.
        let settled = started.is_some_and(|at| now - at > Duration::from_secs(4));
        if settled {
            confirmed_early.get_or_insert(confirmed);
        }
        while let Ok(event) = viewer_events.try_recv() {
            match event {
                LinkEvent::Video { data, intact } => {
                    let keyframe = data[4] == 0x67;
                    if keyframe {
                        if let Some(since) = broken_since.take()
                            && settled
                        {
                            results.frozen += now - since;
                        }
                    } else if !intact && broken_since.is_none() {
                        broken_since = Some(now);
                        asked = now;
                        viewer.request_keyframe();
                    }
                    if broken_since.is_some() && now - asked > Duration::from_millis(500) {
                        asked = now;
                        viewer.request_keyframe();
                    }
                    if broken_since.is_none() && settled {
                        let digits = std::str::from_utf8(&data[5..17]).unwrap();
                        let sent = Duration::from_micros(digits.parse().unwrap());
                        let took = (now - epoch).saturating_sub(sent);
                        results.extra.push(took.saturating_sub(path.one_way));
                        sizes.push_back(data.len());
                    }
                }
                LinkEvent::Control(data) if data.starts_with(FILES) => {
                    let message = decode(&data[FILES.len()..]).unwrap();
                    if let FileMessage::Written { total, .. } = message {
                        confirmed = total;
                    }
                    viewer_files.receive(message);
                }
                LinkEvent::Control(data) => {
                    let sent = u64::from_le_bytes(data.try_into().unwrap());
                    if settled {
                        results
                            .pings
                            .push(now - epoch - Duration::from_micros(sent));
                    }
                }
                LinkEvent::Closed(reason) => panic!("viewer closed: {reason}"),
                _ => {}
            }
        }
        if started.is_some() && now >= next_mouse {
            // Someone moving a fast mouse.
            next_mouse = now + Duration::from_millis(2);
            viewer.send_pointer(vec![1; 9]);
        }
        if started.is_some() && now >= next_ping {
            next_ping = now + Duration::from_millis(50);
            let sent = (now - epoch).as_micros() as u64;
            viewer.send_small(sent.to_le_bytes().to_vec());
        }
        if started.is_some() && now >= next_frame {
            next_frame += Duration::from_micros(16_667);
            if !host.is_congested() {
                frame += 1;
                // Mostly small changes, and now and then a whole new window.
                let average = bitrate as usize / 8 / 60;
                let size = match (std::mem::take(&mut wants_keyframe), frame % 90) {
                    (true, _) => average * 5,
                    (_, 0..=2) => average * 2,
                    (_, n) => average * (60 + n as usize % 50) / 100,
                };
                let is_keyframe = size == average * 5;
                results.keyframes += u32::from(is_keyframe && settled);
                let mut data = vec![0, 0, 0, 1, if is_keyframe { 0x67 } else { 0x61 }];
                data.extend(format!("{:012}", (now - epoch).as_micros()).bytes());
                if is_keyframe {
                    data.extend([0, 0, 0, 1, 0x68, 5, 5, 5, 0, 0, 0, 1, 0x65]);
                }
                data.resize(size.max(60), 7);
                host.send_video(data, now);
            }
        }
        std::thread::sleep(Duration::from_micros(300));
    }
    if let Some(since) = broken_since {
        results.frozen += since.elapsed();
    }
    let total: usize = sizes.iter().sum();
    results.megabits = total as f64 * 8.0 / 1e6 / (seconds - 4) as f64;
    drop((host_files, viewer_files));
    let file = confirmed - confirmed_early.unwrap_or(0);
    results.file_megabits = file as f64 * 8.0 / 1e6 / (seconds - 4) as f64;
    viewer.close();
    host.close();
    // The file threads need a moment to let go of their files.
    std::thread::sleep(Duration::from_millis(200));
    let _ = std::fs::remove_dir_all(sim_folder(name));
    results
}

fn report(name: &str, path: Path) {
    report_with(name, path, None);
}

fn report_with(name: &str, path: Path, file_from: Option<Role>) {
    report_results(name, stream(path, None, 16, name, file_from));
}

/// Needs a server without a TURN key that's set up, in `POPDESK_ROOM_SERVER`.
fn report_room(name: &str, path: Path) {
    let Ok(server) = std::env::var("POPDESK_ROOM_SERVER") else {
        return;
    };
    let (_, room) = crate::net::tests::ask_for_a_relay(&Server::parse(&server).unwrap());
    let mut room = room.unwrap();
    // A real server is already far away.
    if let Ok(server) = server.parse() {
        let port = tunnel(path, server);
        let far_away = Server::parse(&format!("127.0.0.1:{port}")).unwrap();
        room = Room::new(&far_away, room.id().into());
    }
    report_results(name, stream(path, Some(room), 16, name, None));
}

fn report_results(name: &str, mut results: Results) {
    let mut at = |list: fn(&mut Results) -> &mut Vec<Duration>, part: usize| {
        let list = list(&mut results);
        list.sort();
        list.get(list.len() * part / 100)
            .map_or(0, Duration::as_millis)
    };
    let (e50, e95, e99) = (
        at(|r| &mut r.extra, 50),
        at(|r| &mut r.extra, 95),
        at(|r| &mut r.extra, 99),
    );
    let (p50, p95, p99) = (
        at(|r| &mut r.pings, 50),
        at(|r| &mut r.pings, 95),
        at(|r| &mut r.pings, 99),
    );
    println!(
        "{name}: frames late by {e50}/{e95}/{e99} ms, ping {p50}/{p95}/{p99} ms (half/95%/99%), \
         {:.0} fps, {:.1} Mbit/s, frozen {:.0} ms of 12 s, {} keyframes, file {:.1} Mbit/s",
        results.extra.len() as f64 / 12.0,
        results.megabits,
        results.frozen.as_secs_f64() * 1000.0,
        results.keyframes,
        results.file_megabits,
    );
}

fn far(megabits: u64, loss: u64) -> Path {
    Path {
        one_way: Duration::from_millis(100),
        bits_per_second: megabits * 1_000_000,
        buffer: Duration::from_millis(250),
        loss,
    }
}

#[test]
#[ignore]
fn simulated_far_fast() {
    report("fast line, no loss ", far(40, 0));
}

#[test]
#[ignore]
fn simulated_far_slow() {
    report("slow line, no loss ", far(8, 0));
}

#[test]
#[ignore]
fn simulated_far_lossy() {
    report("fast line, 0.3% lost", far(40, 30));
}

#[test]
#[ignore]
fn simulated_far_slow_lossy() {
    report("slow line, 0.3% lost", far(8, 30));
}

#[test]
#[ignore]
fn simulated_file_along_with_the_video() {
    report_with("file along, 20 Mbit", far(20, 0), Some(Role::Host));
}

#[test]
#[ignore]
fn simulated_file_along_on_a_slow_line() {
    report_with("file along, 5 Mbit", far(5, 0), Some(Role::Host));
}

#[test]
#[ignore]
fn simulated_file_against_the_video() {
    report_with("file against, 20 Mbit", far(20, 0), Some(Role::Viewer));
}

/// With `POPDESK_ROOM_SERVER` on the internet, this shows how the relay really does.
#[test]
#[ignore]
fn real_room() {
    let path = Path {
        one_way: Duration::ZERO,
        ..far(40, 0)
    };
    report_room("room", path);
}

#[test]
#[ignore]
fn simulated_room_far_fast() {
    report_room("room, fast line, no loss ", far(40, 0));
}

#[test]
#[ignore]
fn simulated_room_far_slow() {
    report_room("room, slow line, no loss ", far(8, 0));
}

#[test]
#[ignore]
fn simulated_room_far_lossy() {
    report_room("room, fast line, 0.1% lost", far(40, 10));
}

#[test]
#[ignore]
fn simulated_file_alone_lossy() {
    report_with("file, 40 Mbit, 0.1% lost", far(40, 10), Some(Role::Host));
}

#[test]
#[ignore]
fn simulated_file_alone_very_lossy() {
    report_with("file, 40 Mbit, 0.5% lost", far(40, 50), Some(Role::Host));
}

#[test]
#[ignore]
fn simulated_file_nearby() {
    let near = Path {
        one_way: Duration::from_millis(1),
        ..far(300, 0)
    };
    report_with("file nearby, 300 Mbit", near, Some(Role::Host));
}
