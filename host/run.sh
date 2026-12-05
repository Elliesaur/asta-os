#!/usr/bin/env bash
# Boot Asta. Default: the qcow2 under OVMF, like an installed machine.
# --dev: direct kernel boot. --pc: as a plain PC (no virtio; agent on the screen).
# --iso: the live ISO. --vnc: the screen over VNC. --model NAME: the native agent's model.
exec python3 "$(dirname "$0")/asta.py" run "$@"
