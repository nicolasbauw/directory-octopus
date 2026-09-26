#!/bin/sh
# Installe le build release local dans ~/.local/bin/directory-octopus, compressé par UPX
# s'il est disponible : c'est ce binaire que lance le raccourci du bureau
# (~/.local/share/applications/directory-octopus.desktop).
#
# target/release reste un binaire normal (cargo run, débogueur) : upx -o
# écrit une copie, l'original n'est pas modifié. S'il a été compressé sur
# place auparavant, il est d'abord décompressé (sinon upx refuse de le
# recompresser et cargo ne le reconstruit pas tant que les sources ne
# changent pas).
set -e
cd "$(dirname "$0")"
src=target/release/directory_octopus
dest="$HOME/.local/bin/directory-octopus"

cargo build --release
mkdir -p "$(dirname "$dest")"
if command -v upx >/dev/null 2>&1; then
    if upx -q -t "$src" >/dev/null 2>&1; then
        upx -q -d "$src" >/dev/null
    fi
    # upx-lx : --auto (--best jusqu'à 64 Mio) ; l'UPX officiel ne le connaît pas
    if upx --version 2>/dev/null | grep -q '^upx-lx'; then level=--auto; else level=--best; fi
    rm -f "$dest.tmp"
    upx -q "$level" -o "$dest.tmp" "$src" >/dev/null
else
    cp "$src" "$dest.tmp"
fi
# remplacement atomique : fonctionne même si l'application est ouverte
chmod 755 "$dest.tmp"
mv -f "$dest.tmp" "$dest"
echo "installé : $dest ($(stat -c %s "$dest") octets)"
