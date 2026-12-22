<p align="center">
  <img src="assets/logo.svg" width="96" alt="BubbleWorks logo">
</p>

<h1 align="center">BubbleWorks</h1>

<p align="center">
  A cart player for live playout on Windows.<br>
  Named for the director's call for "bubble".
</p>

<p align="center">
  <a href="https://github.com/amsound/BubbleWorks/releases/latest"><b>Download</b></a> ·
  <a href="https://github.com/amsound/BubbleWorks/blob/HEAD/docs/user-guide.md">User guide</a> ·
  <a href="https://github.com/amsound/BubbleWorks/blob/HEAD/docs/decisions.md">Design decisions</a>
</p>

<table>
  <tr>
    <td><img src="docs/images/main-windows-light.png" alt="BubbleWorks, light appearance, tiles playing"></td>
    <td><img src="docs/images/main-windows-dark.png" alt="BubbleWorks, dark appearance, tiles playing"></td>
  </tr>
  <tr>
    <td align="center">Light</td>
    <td align="center">Dark</td>
  </tr>
</table>

BubbleWorks plays audio from a wall of tiles, from a mouse, a touch screen, hot keys or MIDI.
It is built for shows that cannot stop: a trigger never waits for the disk, and a lost
audio device or a crash costs as little as possible. It opens SpotOn sessions and
packages, so an existing show moves across as it is.

## Features

- **Tile wall:** pages of tiles with colours, groups, hot keys and MIDI notes. Playing
  tiles show a ring and a progress bar (or a clock, or just the countdown) that read on
  any colour.
- **Tile setup:** waveform, trims, Intro/Main/Outro sections, fades, gain, pan, speed and
  play delay. Times can be typed, pasted or set at the playhead.
- **Starts at once:** short files play from memory, and long ones stream from disk behind
  a few seconds held in memory.
- **Formats:** WAV, AIFF, FLAC, MP3, AAC/M4A, ALAC and Ogg Vorbis.
- **Several outputs:** stereo pairs, mono channels or 5.1, across one or more devices,
  Dante Virtual Soundcard included. A lost device falls back to the system output and
  returns when it is back.
- **Self-contained sessions:** a session is a folder holding its audio, so it can be
  copied, backed up or handed to another computer.
- **Safe:** autosave every 30 seconds with recovery after a crash, backups of earlier saves, a
  Playout Log, and Show mode to lock the wall during a show.
- **SpotOn import:** sessions (`.dta`) and packages (`.pkg`) open as new sessions, or are
  added to the one open, with a report of anything that needs a look.

## Getting started

1. Download the Windows zip from [Releases](../../releases/latest), unzip it and run
   `BubbleWorks.exe`. The app is not signed, so SmartScreen asks first: More info, then
   Run anyway.
2. Choose File ▸ New Session…, or open a BubbleWorks or SpotOn session with File ▸ Open….
3. Drop audio files onto the wall, and click a tile to play it.

Settings ▸ Audio sets up outputs; the [user guide](docs/user-guide.md) covers the rest.

<table>
  <tr>
    <td><img src="docs/images/cart-setup-light.png" alt="Tile setup, light appearance, a tile playing"></td>
    <td><img src="docs/images/cart-setup-dark.png" alt="Tile setup, dark appearance, a tile playing"></td>
  </tr>
  <tr>
    <td align="center">Tile setup</td>
    <td align="center">Tile setup, dark</td>
  </tr>
  <tr>
    <td><img src="docs/images/quick-edit-light.png" alt="Quick edit, light appearance"></td>
    <td><img src="docs/images/quick-edit-dark.png" alt="Quick edit, dark appearance"></td>
  </tr>
  <tr>
    <td align="center">Quick edit</td>
    <td align="center">Quick edit, dark</td>
  </tr>
</table>

## Good to know

- On Windows, BubbleWorks sets each output device it uses to its mixer rate (48 kHz by
  default, or 44.1 kHz) so that Windows does not convert the audio again. This changes
  the device's default format for every app, and it stays after BubbleWorks quits.
- Every push to `main` is built for Windows and published as the **Test build**
  pre-release, for testing only.

## Building from source

Rust 1.90 or later:

```bash
cargo run --release -p bubble-ui
```

[crates/bubble-ui](crates/bubble-ui/README.md) covers the interface, test aids and
cross-building for Windows; platform status says what has
been tested where.

## Licence

The interface is made with [Slint](https://slint.dev), and BubbleWorks is built on many
other open-source libraries: see [Acknowledgements](docs/acknowledgements.md).

BubbleWorks is free software: you can redistribute it and/or modify it under the terms of the
GNU General Public License as published by the Free Software Foundation, either version 3
of the License, or (at your option) any later version. See [LICENSE](LICENSE).
