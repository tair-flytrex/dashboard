# dashboard

## run

```sh
./install-agent.sh   # once, and after changing the agent
cargo run --release
```

## config

Optional, in `~/.config/dashboard/config.yml`:

```yaml
# On working days, a flashing reminder pops up at this time (24-hour HH:MM)
# if today's cibus is still unused. Esc snoozes it for 10 minutes.
cibus-remind-time: 13:00
```
