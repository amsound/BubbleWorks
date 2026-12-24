// A pretend MIDI controller that comes and goes, for the soak on a Mac: BubbleWorks must
// notice it go and open it again each time it is back. It needs no real device.
//
//   swiftc -O scripts/midi-comes-and-goes.swift -o midi-comes-and-goes
//   ./midi-comes-and-goes run [hours] [quick]  > midi.log    (7.75 hours; stop: Ctrl-C or kill)
//   ./midi-comes-and-goes check midi.log <bubble.log> [bubble.1.log ...]
//
// Start it first and BubbleWorks within 2 minutes (the pad is there that long at first):
// BubbleWorks opens a device by itself only if it has seen it before. Started later, press
// Rescan once while the pad is there. Stop this first, and BubbleWorks 20 s
// or more later, once it has seen the pad go: beside a soak, which ends by itself, give
// this 15 minutes less (it finishes its last round, up to 6 minutes; the default suits the
// soak's 8 hours). Stopping by hand, wait until the pad has been there or away for 15 s. `check` pairs the
// logs by the time of day, so older runs in the same BubbleWorks log do not matter; give it
// every log of the night (a big one is carried on in a new file), the originals or copies
// that keep their dates. The Mac must not sleep (`caffeinate -s`): BubbleWorks' log clock
// stops then, and the times no longer match.
//
// There for 1 to 5 minutes, away for 10 to 60 s (`quick`: 15 to 20 s and 10 to 14 s, and
// 30 s at first). Away is always longer than two of BubbleWorks' looks at the device list
// (3 s apart), as it closes a device only when two looks in a row miss it. Like a real
// controller, it keeps its name and system id. While there it sends one control change a
// second (channel 16, CC 119) at value 0, a "released" button, so it starts no cart (unless
// one is bound to that very control with its threshold at 0).
import CoreMIDI
import Foundation

let name = "BubbleWorks Soak Pad"
let uniqueID: MIDIUniqueID = 0x4255_424C

func fail(_ s: String) -> Never {
    FileHandle.standardError.write((s + "\n").data(using: .utf8)!)
    exit(2)
}

let stampFormat: DateFormatter = {
    let f = DateFormatter()
    f.locale = Locale(identifier: "en_US_POSIX")
    f.dateFormat = "yyyy-MM-dd HH:mm:ss"
    return f
}()

func say(_ s: String) {
    print("\(stampFormat.string(from: Date())) \(s)")
    fflush(stdout)
}

/// The pad, when it is there; used by the run and by a stop from outside, one at a time.
let turn = NSLock()
var source: MIDIEndpointRef = 0

/// Ctrl-C or kill: the pad goes as at any other time, and the log says so.
func stopCleanly() -> [DispatchSourceSignal] {
    [SIGINT, SIGTERM].map { sig in
        signal(sig, SIG_IGN)
        let s = DispatchSource.makeSignalSource(signal: sig, queue: .global())
        s.setEventHandler {
            turn.lock()
            if source != 0 {
                MIDIEndpointDispose(source)
                say("AWAY for good")
            }
            say("STOPPED")
            exit(0)
        }
        s.resume()
        return s
    }
}

func run(hours: Double, quick: Bool) {
    var client = MIDIClientRef()
    guard MIDIClientCreate("BubbleWorks soak" as CFString, nil, nil, &client) == noErr else {
        fail("no MIDI client")
    }
    let signals = stopCleanly()
    let end = Date().addingTimeInterval(hours * 3600)
    var first = true
    while Date() < end {
        turn.lock()
        var err = MIDISourceCreate(client, name as CFString, &source)
        guard err == noErr else { fail("no pretend device: \(err)") }
        err = MIDIObjectSetIntegerProperty(source, kMIDIPropertyUniqueID, uniqueID)
        guard err == noErr else { fail("its id is taken (is another copy running?): \(err)") }
        let there = first ? (quick ? 30 : 120)
            : quick ? Int.random(in: 15...20) : Int.random(in: 60...300)
        first = false
        say("THERE for \(there) s")
        turn.unlock()
        for _ in 0..<there {
            var list = MIDIPacketList()
            let start = MIDIPacketListInit(&list)
            _ = MIDIPacketListAdd(&list, MemoryLayout<MIDIPacketList>.size, start, 0, 3,
                                  [0xBF, 119, 0])
            MIDIReceived(source, &list)
            Thread.sleep(forTimeInterval: 1)
        }
        let away = quick ? Int.random(in: 10...14) : Int.random(in: 10...60)
        turn.lock()
        MIDIEndpointDispose(source)
        source = 0
        say("AWAY for \(away) s")
        turn.unlock()
        Thread.sleep(forTimeInterval: Double(away))
    }
    say("DONE")
    withExtendedLifetime(signals) {}
}

func lines(_ path: String) -> [Substring] {
    guard let d = FileManager.default.contents(atPath: path) else { fail("cannot read \(path)") }
    return String(decoding: d, as: UTF8.self).split(separator: "\n")
}

typealias Line = (at: Date, text: String)

/// This tool's log: every line begins with its time.
func padLog(_ path: String) -> [Line] {
    lines(path).compactMap { l in
        stampFormat.date(from: String(l.prefix(19))).map { ($0, String(l.dropFirst(20))) }
    }
}

/// BubbleWorks' log: seconds since it started, `[   12.345]`, and a line with the time of
/// day at each start. The logs are given in any order; a file that carries on from another
/// has no start line of its own, so they are read oldest first.
func bubbleLog(_ paths: [String]) -> [Line] {
    let byAge = paths.sorted {
        let when = { (p: String) in
            (try? FileManager.default.attributesOfItem(atPath: p)[.modificationDate]) as? Date
                ?? .distantPast
        }
        return when($0) < when($1)
    }
    let time = try! NSRegularExpression(pattern: "\\d{4}-\\d\\d-\\d\\d \\d\\d:\\d\\d:\\d\\d")
    var started: Date?
    var out: [Line] = []
    for l in byAge.flatMap(lines) {
        guard l.hasPrefix("["), let close = l.firstIndex(of: "]"),
              let secs = Double(l[l.index(after: l.startIndex)..<close]
                  .trimmingCharacters(in: .whitespaces)) else { continue }
        let text = String(l[l.index(after: close)...])
        if text.contains("---- BubbleWorks") && text.contains(" starting ("),
           let m = time.firstMatch(in: text, range: NSRange(text.startIndex..., in: text)),
           let r = Range(m.range, in: text), let d = stampFormat.date(from: String(text[r])) {
            started = d.addingTimeInterval(-secs)
        }
        if let started { out.append((started.addingTimeInterval(secs), text)) }
    }
    return out
}

/// BubbleWorks must open the pad within this long of its coming, and see it gone within
/// this long of its going: two looks 3 s apart and its three tries at opening.
let limit = 15.0

/// Each time the pad came it must have been opened, and each time it went, lost.
func check(_ mine: String, _ logs: [String]) {
    let pad = padLog(mine), bubble = bubbleLog(logs)
    guard let begin = pad.first?.at, let finish = pad.last?.at else { fail("nothing in \(mine)") }
    let during = bubble.filter { $0.at >= begin.addingTimeInterval(-2) }
    guard let opensAt = during.first?.at, let last = during.last?.at else {
        print("FAIL: nothing from BubbleWorks in that time")
        exit(1)
    }
    func heard(_ what: [String], from: Date) -> Bool {
        during.contains { l in
            l.at >= from.addingTimeInterval(-1.5) && l.at <= from.addingTimeInterval(limit)
                && what.contains { l.text.contains("MIDI device \($0): \(name)") }
        }
    }
    var opened = 0, noticed = 0, early = 0, late = 0
    var missed: [String] = []
    for (i, e) in pad.enumerated() {
        let came = e.text.hasPrefix("THERE"), went = e.text.hasPrefix("AWAY")
        guard came || went else { continue }
        // BubbleWorks started a little later: it opens the pad as it starts.
        let from = max(e.at, opensAt)
        if i + 1 < pad.count, pad[i + 1].at <= from { early += 1; continue }
        if heard(came ? ["opened", "connected", "reconnected"] : ["lost"], from: from) {
            if came { opened += 1 } else { noticed += 1 }
        } else if last < e.at.addingTimeInterval(limit) {
            late += 1 // its log ends before it had to answer
        } else {
            missed.append("\(stampFormat.string(from: e.at)) \(came ? "not opened" : "not seen to go")")
        }
    }
    let bad = ["not opened", "could not be opened", "opening failed", "not answering",
               "panicked", "problem", "watch failed", "watch stopped", "watch not started",
               "MIDI unavailable", "MIDI not listed"]
    let trouble = during.filter { l in
        l.at <= finish.addingTimeInterval(limit) && l.text.contains("MIDI")
            && bad.contains { l.text.contains($0) }
    }
    print("opened \(opened), seen to go \(noticed), missed \(missed.count), "
        + "before BubbleWorks \(early), after its log ends \(late), MIDI problems \(trouble.count)")
    missed.prefix(20).forEach { print("  \($0)") }
    trouble.prefix(20).forEach { print("  \(stampFormat.string(from: $0.at))\($0.text)") }
    if during.contains(where: { $0.text.contains("new MIDI device found: \(name)") }) {
        print("  BubbleWorks had never seen the pad: press Rescan once while it is there")
    }
    if early > 2 || late > 0 { print("  BubbleWorks' log covers only part of the run") }
    let ok = opened > 1 && noticed > 0 && missed.isEmpty && trouble.isEmpty && early <= 2 && late == 0
    print(ok ? "PASS" : "FAIL")
    exit(ok ? 0 : 1)
}

let a = Array(CommandLine.arguments.dropFirst())
switch a.first {
case "run":
    let rest = a.dropFirst().filter { $0 != "quick" }
    guard let hours = rest.isEmpty ? 7.75 : Double(rest.first!), hours > 0 else { fail("hours?") }
    run(hours: hours, quick: a.contains("quick"))
case "check" where a.count >= 3:
    check(a[1], Array(a.dropFirst(2)))
default:
    fail("usage: midi-comes-and-goes run [hours] [quick] | check <midi.log> <bubble.log>...")
}
