# shellcheck shell=sh
# Scripts that run Cargo from / avoid the committed crates.io source
# replacement. Workspace manifests still select named registries with
# `registry = "..."`, so export_named_registries ROOT exports each
# [registries.NAME] index in ROOT/.cargo/config.toml as
# CARGO_REGISTRIES_NAME_INDEX, which Cargo reads from any directory.
export_named_registries() {
    while read -r registry_name registry_index; do
        [ -n "$registry_name" ] || continue
        export "CARGO_REGISTRIES_${registry_name}_INDEX=$registry_index"
    done <<EOF
$(awk '
    /^\[/ {
        name = ""
        if ($0 ~ /^\[registries\.[A-Za-z0-9_-]+\][ \t]*$/) {
            name = $0
            sub(/^\[registries\./, "", name)
            sub(/\].*$/, "", name)
            name = toupper(name)
            gsub(/-/, "_", name)
        }
        next
    }
    name != "" && /^index[ \t]*=[ \t]*"[^"]*"/ {
        value = $0
        sub(/^index[ \t]*=[ \t]*"/, "", value)
        sub(/".*$/, "", value)
        print name, value
    }
' "$1/.cargo/config.toml")
EOF
}
