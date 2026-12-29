#!/usr/bin/env bash
# Run the actual publish-release shell step with only its gh boundary replaced.
set -euo pipefail
export GITHUB_REPOSITORY=fixture/control GITHUB_REF_NAME=v0.8.0
export GITHUB_SHA=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
export draft="$PWD/draft"

gh() {
    [[ $1 == release && $3 == "$GITHUB_REF_NAME" ]] || return 64
    case "$2" in
        view)
            [[ -d $draft ]] || return 1
            find "$draft" -type f -printf '%f\n' |
                jq -Rn '{isDraft:true, assets:[inputs | {name:.}]}'
            ;;
        create)
            # Model the integration's permissions for an existing non-tip tag.
            [[ " $* " == *" --verify-tag "* && " $* " != *" --target"* ]] || return 64
            mkdir "$draft"
            ;;
        upload)
            local file=$4 name=${4##*/}
            [[ ! -e $draft/$name && ! -e published ]] || return 65
            cp "$file" "$draft/$name"
            echo "$name" >> uploads
            # Simulate losing the response after a durable first upload.
            if [[ $attempt == 1 ]]; then exit 75; fi
            ;;
        download)
            [[ $4 == --dir ]] || return 64
            cp -r "$draft" "$5"
            ;;
        edit)
            [[ $4 == --draft=false ]] || return 64
            diff -qr release-assets "$draft"
            touch published
            ;;
        *) return 64 ;;
    esac
}
export -f gh

status=0
attempt=1 bash -euo pipefail publish.sh || status=$?
[[ $status == 75 && ! -e published && $(wc -l < uploads) == 1 ]]
attempt=2 bash -euo pipefail publish.sh
[[ -f published && $(wc -l < uploads) == 3 ]]
diff -qr release-assets "$draft"
echo 'Draft resumed: one retained, two uploaded, all three byte-identical before publication'
