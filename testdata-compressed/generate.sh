#!/bin/sh
# Regenerates the compressed test files with DCMTK (dump2dcm, dcmcjpeg); see README.md in this directory.
set -eu
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Writes a 64x64 MONOCHROME2 dump; pixel (x, y) of frame f is (y * 64 + x) * scale + offset + f * step.
dump() {
    out=$1 frames=$2 bits_stored=$3 signed=$4 scale=$5 offset=$6 step=$7 uid=$8
    {
        echo "(0008,0016) UI =SecondaryCaptureImageStorage"
        echo "(0008,0018) UI [2.25.$uid]"
        echo "(0008,0060) CS [OT]"
        echo "(0010,0010) PN [Compressed^Test]"
        echo "(0020,000d) UI [2.25.${uid}1]"
        echo "(0020,000e) UI [2.25.${uid}2]"
        echo "(0028,0002) US 1"
        echo "(0028,0004) CS [MONOCHROME2]"
        echo "(0028,0008) IS [$frames]"
        echo "(0028,0010) US 64"
        echo "(0028,0011) US 64"
        echo "(0028,0100) US 16"
        echo "(0028,0101) US $bits_stored"
        echo "(0028,0102) US $((bits_stored - 1))"
        echo "(0028,0103) US $signed"
        awk -v frames="$frames" -v scale="$scale" -v offset="$offset" -v step="$step" 'BEGIN {
            printf "(7fe0,0010) OW "
            for (f = 0; f < frames; f++)
                for (i = 0; i < 4096; i++) {
                    v = i * scale + offset + f * step
                    if (v < 0) v += 65536
                    printf "%s%04x", (f == 0 && i == 0) ? "" : "\\", v
                }
            printf "\n"
        }'
    } >"$work/$out.txt"
    dump2dcm --line 100000 --write-xfer-little "$work/$out.txt" "$work/$out.dcm"
}

dump signed16 2 16 1 16 -32768 8 1001
dump unsigned12 1 12 0 1 0 0 1002

dcmcjpeg --encode-lossless-sv1 "$work/signed16.dcm" jpeg-lossless-sv1-signed16.dcm
dcmcjpeg --encode-lossless --selection-value 6 "$work/unsigned12.dcm" jpeg-lossless-sv6-12bit.dcm
dcmcjpeg --encode-extended "$work/unsigned12.dcm" jpeg-extended-12bit.dcm
