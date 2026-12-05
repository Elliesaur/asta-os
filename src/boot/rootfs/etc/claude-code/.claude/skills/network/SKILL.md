---
name: network
description: Set up Asta's network (DHCP, static addresses, routes, DNS, Wi-Fi) with asta-cli, the IOS-style network CLI. Use for any network configuration.
---

# Network setup with asta-cli

asta-cli works without a model or network. Run commands non-interactively:

```
asta-cli -c "show ip interface brief"
asta-cli -c "conf t; int eth0; ip address 192.168.1.50 255.255.255.0; exit; ip route 0.0.0.0 0.0.0.0 192.168.1.1; ip name-server 1.1.1.1; end"
asta-cli -c "conf t; int wlan0; ssid HomeNet; password ...; ip address dhcp; end"
asta-cli -c "show wlan scan"
```

Changes apply at once; leaving config mode runs a check (link, address, gateway). If it passes, the settings are saved; if not, they revert after the timer (`--revert SECS`, default 45). `write memory` saves now; `rollback` restores the saved settings.

In QEMU's default setup (user networking with restrict=on), the VM has no route to the internet: HTTPS goes through the host's egress proxy (`HTTPS_PROXY`), and there's no DNS server. Don't "fix" that; it's the security boundary.
