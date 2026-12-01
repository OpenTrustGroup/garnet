#!/bin/bash

set -eo pipefail; [[ "${TRACE}" ]] && set -x

base_path="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
dts_path="${2:-${base_path}/tbox_dts}"

if [[ -z ${1} ]]; then
    echo "Usage: ${0} <output_dtb_path> [input_dts_path [dtc_flags]]"
    exit 1
fi

dts_path=$(realpath ${dts_path})
dtb_path="${1}"

mkdir -p "$(dirname ${dtb_path})"

# The test devicetree passes -@ as a third argument: it keeps the labels in
# /__symbols__, through whose "its" symbol vmm finds the guest's GIC ITS on
# hardware (get_its_paddr); without it the ITS is not emulated and the guest
# faults on its first ITS register access. The product's tbox_dtb is made
# with no flags, as before.
dtc ${3} -o ${dtb_path} -S 4096 ${dts_path}
