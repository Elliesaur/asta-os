#!/usr/bin/env bash
# Make a VM for virt-manager (libvirt) from what host/build.sh built: UEFI
# without Secure Boot, the disk copied to /var/lib/libvirt/images, NAT. Then
# start it from virt-manager like any other VM.
#   host/make-vm.sh                 the built disk (out/asta.qcow2)
#   host/make-vm.sh --iso           the live ISO and an empty disk to install onto
#   host/make-vm.sh --name NAME     another name than "asta"
# Uses sudo to copy into libvirt's images and to define the VM.
exec python3 "$(dirname "$0")/asta.py" make-vm "$@"
