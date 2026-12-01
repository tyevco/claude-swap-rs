## 3. Run auto-switch in the background (optional)

```sh
cswap service install
cswap service status
```

This writes a systemd user unit, `~/.config/systemd/user/cswap-auto.service`, and enables it with
`systemctl --user`. It starts with your user session and logs to `cswap-auto.log` in the backup
root. See [Background service](../use/service.md).

- It needs a running user systemd (`systemctl --user status` should answer). Without one,
  `install` still writes the unit and tells you to run
  `systemctl --user enable --now cswap-auto.service` once it is available. On WSL, enable systemd
  in `/etc/wsl.conf` first.
- A user unit runs while you are logged in. To keep it running with no session open (a headless
  server you SSH into now and then), enable lingering for your user. This is standard systemd
  behaviour, not something cswap sets up:

  ```sh
  sudo loginctl enable-linger "$USER"
  ```
