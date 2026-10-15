#!/bin/bash

set -eo pipefail; [[ "${TRACE}" ]] && set -x

base_path="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
dts_path="${2:-${base_path}/tbox_dts}"

if [[ -z ${1} ]]; then
    echo "Usage: ${0} <output_dtb_path> [input_dts_path]"
    exit 1
fi

dts_path=$(realpath ${dts_path})
dtb_path="${1}"

mkdir -p "$(dirname ${dtb_path})"

# -@ keeps the labels in /__symbols__: on hardware vmm finds the guest's GIC ITS
# through the "its" symbol (get_its_paddr), and without it the ITS is not
# emulated and the guest faults on its first ITS register access.
dtc -@ -o ${dtb_path} -S 4096 ${dts_path}
