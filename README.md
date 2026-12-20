# personal-voice-chat
A personal voice chat application that communicates on the local network.
Windows only, written in Rust with Dear ImGui. One program does both jobs: it can host a room or join one.

## Use
1. Run `powershell -ExecutionPolicy Bypass -File package.ps1`. It creates `dist/Voice Chat.exe`, plus a zip of it for sharing. Copy the program to both PCs; there is nothing to install.
2. On one PC, click **Host a room**. If Windows Firewall asks, allow access on the type of network you are using. The window shows the address to give to others.
3. On the other PC, type that address and click **Join**.

The host takes part in the call too, and the room closes when the host leaves. Up to 16 people can join.
Wear headphones: there is no echo cancellation.

### "No answer from the host"
The host's firewall is usually blocking UDP port 47800. On the host, in PowerShell **as administrator**:

```powershell
New-NetFirewallRule -DisplayName "Voice Chat" -Direction Inbound -Protocol UDP -LocalPort 47800 -RemoteAddress LocalSubnet -Action Allow
```

If a blocking rule for `Voice Chat.exe` already exists (from clicking Cancel on the firewall prompt), delete it too: block rules win.

## How it works
- `src/net.rs`: the UDP protocol, the server (relays each person's voice to everyone else) and the client.
- `src/audio.rs`: microphone and speakers through WASAPI, converted to 48 kHz mono.
- `src/state.rs`: state shared between threads, and the jitter buffer (60 ms).
- `src/main.rs`: the interface.

Voice is uncompressed 16-bit PCM, about 0.8 Mbit/s per speaker. There is no encryption or password,
so anyone on the same network can join or listen. Don't expose the port to the internet.

Run the tests with `cargo test`.
