<p align="center">
  <img src="src/logo.png" alt="AudioSender Logo" width="200">
</p>

<h1 align="center">🔊 AudioSender</h1>

<p align="center">
  <strong>Low-latency audio streaming from a Windows PC to a Mac or another PC.</strong>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/version-0.3.0-blue?style=for-the-badge" alt="Version">
  <img src="https://img.shields.io/badge/license-MIT-green?style=for-the-badge" alt="License">
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20macOS-lightgrey?style=for-the-badge" alt="Platform">
</p>

---

AudioSender plays the sound of one computer on another over your local network. It is made for
gaming: play on the PC and listen through headphones connected to your Mac, and talk back
through the Mac's microphone. It is written in **Rust** and costs the gaming PC very little.

## 📋 Table of Contents

- [🚀 Key Features](#-key-features)
- [🛠️ Requirements](#️-requirements)
- [📦 Installation](#-installation)
- [💻 Usage](#-usage)
- [🎤 Microphone](#-microphone)
- [⚙️ Configuration](#️-configuration)
- [⏱️ Latency](#️-latency)
- [🔍 How It Works](#-how-it-works)
- [🩺 Troubleshooting](#-troubleshooting)
- [🔨 Building](#-building)
- [⚖️ License](#️-license)

---

## 🚀 Key Features

*   **⚡ Low latency:** An adaptive buffer that shrinks as readily as it grows, and stays within a limit you set.
*   **📏 Honest numbers:** Shows the latency it measures, separately from what the output device reports.
*   **🎧 Any output device:** Pick speakers or Bluetooth headphones at whatever sample rate and channel count they use.
*   **🔁 Reconnects by itself:** After sleep, a network outage, a restart of either side, or a change of device.
*   **🎚️ Opus or uncompressed:** Opus in its low-delay mode, or 16-bit PCM for a good LAN.
*   **🎤 Microphone back to the PC:** The receiver's microphone arrives on the PC as a microphone that games and voice chat can use, with [VB-CABLE](#-microphone).
*   **📡 Auto-discovery:** Receivers find the sender on the local network.
*   **🖥️ GUI and command line**, with a tray icon on Windows.

| | Send (server) | Receive (client) |
|---|---|---|
| **Windows 10 and later** | ✅ | ✅ |
| **macOS 11 and later** | not yet | ✅ |
| **Linux** | not yet | compiles and is tested, but not packaged |

All versions work with each other in both directions. Low latency, measurement and fast
reconnection need 0.2.0 or later on both sides, the microphone 0.3.0 on both sides.

---

## 🛠️ Requirements

*   **Network:** Both computers on the same local network. Cable is best, 5 GHz Wi-Fi is fine.
*   **Firewall on the sender:** Allow incoming UDP on port **59200**.
*   **Firewall on the receiver:** Allow incoming UDP on port **59100** for auto-discovery.
*   **For the microphone:** [VB-CABLE](https://vb-audio.com/Cable/) on the PC. The microphone
    uses the same connection, so it needs no further firewall rule.

---

## 📦 Installation

**Windows:** Unpack the zip file and run `audio_sender.exe`.

**macOS:** Open the `.dmg` for your Mac (`arm64` for Apple silicon, `x64` for Intel) and drag
AudioSender to Applications. Then:

1.  The app is not notarised by Apple, so macOS blocks the first start. Open **System Settings >
    Privacy & Security**, scroll down and choose **Open Anyway**.
2.  On macOS 15 and later, allow AudioSender to find devices on your local network when asked.
    Without this it receives nothing.
3.  The first time you turn on **Send microphone**, allow AudioSender to use the microphone.

---

## 💻 Usage

### 🎨 GUI

Start the app on both computers. Choose **Server** on the one that plays the game, **Client** on
the one you listen with, and press **START** on both. Leave the server IP empty to find it
automatically.

### ⌨️ Command line

On a Mac the program is at `/Applications/AudioSender.app/Contents/MacOS/audio_sender`.

```bash
# Send
audio_sender server
audio_sender server --device "Speakers (Realtek)" --codec pcm

# Receive
audio_sender client
audio_sender client --connect 192.168.1.50 --output "AirPods Pro" --buffer 3

# Send the Mac's microphone to the PC as well
audio_sender client --mic
audio_sender client --mic --mic-device "USB Microphone"

# Play receivers' microphones somewhere other than VB-CABLE, or not at all
audio_sender server --mic-output "Speakers (Realtek)"
audio_sender server --no-mic

# Print latency and other statistics every 5 seconds
audio_sender client --stats 5

audio_sender list-devices
audio_sender client --help
```

---

## 🎤 Microphone

The client can send its microphone to the server, so that you can talk in games and voice chat
on the PC while you listen on the Mac. Windows has no way for a program to create a microphone,
so the PC needs **VB-CABLE**, a free virtual audio cable:

1.  On the PC, install VB-CABLE from [vb-audio.com/Cable](https://vb-audio.com/Cable/) and
    restart. It adds a playback device, **CABLE Input**, and a recording device, **CABLE Output**.
    Whatever is played into the one can be recorded from the other.
2.  Check in the Windows sound settings that your speakers or headphones are still the default
    playback device. The installer sometimes makes CABLE Input the default, and then the game
    plays into the cable instead of being sent.
3.  On the Mac, tick **🎤 Send microphone**. The meter next to **Mic:** shows what it hears.
4.  The server plays the microphone into CABLE Input by itself. In the game, Discord or any other
    program on the PC, choose **CABLE Output (VB-Audio Virtual Cable)** as the microphone.

Good to know:

*   **Off until you turn it on.** The microphone is only open while it is ticked and a server
    that can play it is connected; macOS then shows its microphone symbol. The permission
    is for one connection only. After a disconnect, sender restart or peer change, clear
    **Send microphone** and tick it again while connected. On the command line, restart
    with `--mic` to renew permission. The app never saves microphone consent to disk.
*   **The Mac's own microphone is used by default.** Using a Bluetooth headset's microphone
    switches the headset to call mode, which plays everything, game sound included, in telephone
    quality. Choose another microphone in the list under the checkbox if you want to.
*   **One microphone at a time.** If several clients send one, the server plays the first. A
    client sends packets all the time while **Send microphone** is ticked, also while you are
    silent, so another client takes over only when that box is cleared on the first one (or it
    disconnects): two seconds without microphone packets.
*   **For a network you trust.** Nothing is encrypted or signed. Any computer that connects
    to the server as a client can also put sound into CABLE Output. Automatic discovery
    does not authenticate the first server that answers; a changed peer or detected reconnect
    cannot inherit permission. Type the server's IP address when you want a particular PC,
    and turn off **Play microphones that receivers send** on servers that don't need it.
    This is not protection against spoofing on an untrusted network.
*   **Latency:** about 30 ms from microphone to CABLE Input, measured with simulated devices on
    one PC, using 64 kbit/s Opus. Decoding it costs the PC 0.15 % of one core.
*   **The server shows** whose microphone it plays and where, or why it cannot (for example when
    VB-CABLE is missing). It never falls back to your speakers by itself.
*   **Older versions:** A 0.2.0 or 0.1.0 server ignores the microphone, and the client says so.

VB-CABLE is made by VB-Audio Software (V.Burel) and is donationware: free to use, with optional
donations to its author. AudioSender does not include it.

---

## ⚙️ Configuration

Use **⚙ Settings** in the GUI. Changes apply at once, also while streaming, unless noted.

| Setting | Side | Default | Meaning |
|---|---|---|---|
| Format | both | Opus | Opus, or uncompressed (needs 1.7 Mbit/s). The client can overrule the server. |
| Bitrate | server | 192 kbit/s | 64 to 320, for Opus |
| Audio per packet | server | 5 ms | 2.5, 5 or 10 ms |
| Volume | both | 100 % / 80 % | The server's and the client's are separate |
| Buffer safety margin | client | 5 ms | 1 to 50 ms. Spare time on top of what the network and the device need. **Not the total latency.** |
| Largest buffer | client | 80 ms | 20 to 300 ms. The adaptive buffer never exceeds this. |
| Output device | client | System default | A device chosen by name is waited for if it is missing |
| Output device buffer | client, macOS | Auto (128 samples) | Windows always uses the driver's own period |
| Send microphone | client | Off | In the main window |
| Microphone | client | Automatic | The computer's own microphone if it has one, otherwise the system default |
| Play microphones that receivers send | server | On | Off also tells clients not to send one |
| Microphone output | server | VB-CABLE | Any output device; nothing is played if VB-CABLE is chosen but missing |
| Server name | server | Computer name | From the next start on |

The file is `%APPDATA%\AudioSender\AudioSender\config\config.toml` on Windows and
`~/Library/Application Support/com.AudioSender.AudioSender/config.toml` on macOS.

---

## ⏱️ Latency

The client shows these numbers separately, because they mean different things:

*   **Measured latency:** From the moment a sample was captured until the receiver hands it to
    its output device. It covers the wait for Windows to hand over a whole block of sound,
    encoding, network, buffering and decoding. Both
    clocks are compared over the network; the error is at most half the round-trip time. An
    automated test compares the number with the actual travel time of a click.
*   **Output device latency:** What the operating system says happens after that. It is **not
    measured**, and with Bluetooth it is often too low. Bluetooth headphones typically add 100
    to 250 ms, which no software on either computer can remove. Use wired or 2.4 GHz headphones
    for fast games.
*   **Configured values:** The safety margin and the largest buffer are limits for the adaptive
    buffer, not latencies.

### Measured on one PC

Sender and receiver as two processes on the same Windows 11 PC (Ryzen 7 5800X), so without a real
network. The sound driver fetches audio every 10 ms, which accounts for most of the time. These
were measured from the moment Windows handed a block over. Counted from its capture, as the
client now does, they would read up to 10 ms higher; that wait was always there, and has not
been measured again.

| Format | Measured latency | Sender | Receiver |
|---|---|---|---|
| Opus, 5 ms packets | 18.7 ms | 1.9 % of one core, 3 MB | 0.6 % of one core, 4 MB |
| Opus, 2.5 ms packets | 18.6 ms | 2.2 % of one core, 3 MB | 0.9 % of one core, 4 MB |
| PCM, 5 ms packets | 16.1 ms | 0.9 % of one core, 3 MB | under 0.5 % of one core, 4 MB |

Memory is for the command line; the window needs more. Without a receiver the sender closes the
capture device and uses 0.2 % of one core.

**Shorter packets hardly help:** Windows delivers sound in blocks of 10 ms, so 2.5 ms packets leave
in groups of four. Uncompressed audio saves the 2.5 ms that Opus looks ahead.

### Simulated networks

No measurement on a Mac or over a real network has been made yet. This is what the real buffer
code does with simulated packet timing (`cargo run --release --example netsim`): 5 minutes each,
PCM, default safety margin of 5 ms. Add 2.5 ms for Opus.

| Network | 2.7 ms device period (typical Mac) | 10 ms device period (typical Windows) | Interruptions |
|---|---|---|---|
| Wired LAN | 18.7 ms | 26.0 ms | none |
| Good Wi-Fi | 25.7 ms | 33.2 ms | none |
| Busy Wi-Fi | 58.7 ms | 58.9 ms | 0.2 to 0.4 per minute |
| Good Wi-Fi with a 60 ms stall every 5 s | 76.0 ms | 83.1 ms | none |

These include the 10 ms the sender waits for each block from Windows. The goal of 10 to 25 ms
is therefore only just in reach over a cable, and not on Wi-Fi.

### Getting it lower

1.  Use a network cable, at least for the sender.
2.  Lower the safety margin to 2 ms. Raise it again if the number of interruptions climbs.
3.  Choose the uncompressed format.

---

## 🔍 How It Works

1.  **Capture:** WASAPI loopback records what Windows plays, woken by the sound system rather
    than by polling.
2.  **Encode:** Opus in restricted low-delay mode, or 16-bit PCM.
3.  **Send:** One UDP packet per 2.5 to 10 ms, straight from the capture thread.
4.  **Reorder and conceal:** The receiver puts packets in order, waits at most 3 ms for a missing
    one, and lets Opus fill the gap if it is lost.
5.  **Buffer:** Every packet's arrival time shows how much spare time there was. The buffer
    aims for the least that keeps the safety margin. It changes size by playing up to 0.5 %
    faster or slower, which is not audible.
6.  **Match clocks:** The same mechanism cancels the difference between the two computers' audio
    clocks, so latency does not build up over hours.
7.  **Play:** Converted to the device's own sample rate and channel count in one step, without
    allocating, locking or logging in the audio callback.
8.  **Microphone:** The same in reverse. The client's audio callback hands the microphone to a
    thread of its own, which converts it to 48 kHz and sends 5 ms Opus packets from the
    client's socket. The server accepts them only from clients it streams to, and plays them
    with the same adaptive buffer into CABLE Input.

The receiver asks for the stream once a second under a fixed identity. Senders drop receivers that
stay silent for 5 seconds and never send one receiver two streams.

To add another system as a sender, implement `CaptureBackend` in `src/audio/capture`.

---

## 🩺 Troubleshooting

*   **"Looking for a sender…" does not end:** Type the server's IP address. Check the firewall, and
    on a Mac **System Settings > Privacy & Security > Local Network**.
*   **Sound breaks up:** Raise the safety margin. If *Lost* climbs too, the network drops packets;
    use Opus and a cable or 5 GHz Wi-Fi.
*   **Latency above 50 ms on Wi-Fi:** The network stalls now and then, and the buffer protects you
    from it. On a Mac, AirDrop and AirPlay Receiver can cause this. Lower the largest buffer if
    you prefer short interruptions.
*   **"UDP port 59200 is in use":** Another program, or a second copy under another name, is sending.
*   **The game hears nothing from the microphone:** Is **CABLE Output** chosen as its
    microphone, and does the server's window mention the microphone? An empty **Mic:** meter on a
    Mac means AudioSender is not allowed to use it: **System Settings > Privacy & Security >
    Microphone**. Mac updates of an unsigned app may ask again.
*   **No game sound after installing VB-CABLE:** Make your speakers or headphones the default
    playback device again in the Windows sound settings.
*   **Game sound turns thin and muffled on the Mac:** A Bluetooth headset's microphone is in use.
    Choose the Mac's own microphone.

---

## 🔨 Building

You need [Rust](https://rustup.rs) 1.85 or later, CMake (4.x works) and a C compiler: Visual Studio
Build Tools on Windows, `xcode-select --install` on macOS. On Linux also install `libasound2-dev`.

```bash
cargo build --release
cargo test
```

On a Mac, create the app and disk image with:

```bash
bash packaging/macos/package.sh target/release/audio_sender arm64
```

GitHub Actions builds and tests Windows x64 and macOS x64, and builds the macOS arm64 disk image
on the same Intel runner, so the downloads never wait for an Apple silicon runner. A separate job
tests on Apple silicon and starts that disk image when GitHub has a runner free. Pushing a tag
such as `v0.3.0` creates a draft release with all downloads, without waiting for that job.

---

## ⚖️ License

Distributed under the **MIT License**. See `LICENSE` for more information.

---

<p align="center">
  Built with ❤️ using <a href="https://www.rust-lang.org/">Rust</a>
</p>
