#!/usr/bin/env bash
#
# Report every match of a regex across the repo's public surfaces.
# Read-only. Usage: scan.sh <pcre> <work-dir>     (see SKILL.md)
set -uo pipefail

[ $# -eq 2 ] || { echo "usage: $0 <pcre> <work-dir>" >&2; exit 2; }
re=$1
repo=${REPO:-wingfoil-io/wingfoil}
review_prs=${REVIEW_PRS:-200}
mkdir -p "$2/api" && work=$(cd "$2" && pwd) || exit 2
api=$work/api
git=$work/full.git

fetch_pages() { # <name> <endpoint>: every page, by number, into <name>.json
    local name=$1 url=$2 page=1 n
    [ -s "$api/$name.json" ] && return
    : >"$api/$name.part"
    while :; do
        gh api "repos/$repo/$url&per_page=100&page=$page" >"$api/$name.page" ||
            { echo "!! $name: page $page failed; not covered"; return; }
        n=$(jq length "$api/$name.page")
        cat "$api/$name.page" >>"$api/$name.part"
        [ "$n" -lt 100 ] && break
        page=$((page + 1))
    done
    mv "$api/$name.part" "$api/$name.json"
}

fetch_reviews() {
    [ -s "$api/reviews.json" ] && return
    [ -s "$api/issues.json" ] || { echo "!! reviews: no PR list; not covered"; return; }
    if jq -rs --argjson n "$review_prs" \
        '[add[] | select(.pull_request) | .number] | sort | reverse | .[:$n][]' "$api/issues.json" |
        xargs -P 6 -I{} gh api "repos/$repo/pulls/{}/reviews?per_page=100" >"$api/reviews.part"; then
        mv "$api/reviews.part" "$api/reviews.json"
    else
        echo "!! reviews: a request failed; not covered"
    fi
}

fetch_git() {
    if [ ! -d "$git" ]; then
        git clone -q --bare "https://github.com/$repo" "$git.part" && mv "$git.part" "$git" ||
            { echo "!! clone failed; tree and history not covered"; return; }
    fi
    git -C "$git" fetch -q --tags origin '+refs/heads/*:refs/heads/*' '+refs/pull/*/head:refs/pull/*/head' ||
        echo "!! fetch failed; branches and PR heads may be stale"
}

fetch_git &
fetch_pages issues 'issues?state=all' &
issues=$!
fetch_pages comments 'issues/comments?sort=created' &
fetch_pages review-comments 'pulls/comments?sort=created' &
fetch_pages releases 'releases?' &
wait "$issues"
fetch_reviews &
wait

show() { # <name>: matching titles/bodies, with context
    [ -s "$api/$1.json" ] || return
    echo "== $1 ($(jq -s 'add | length' "$api/$1.json") scanned)"
    jq -rs --arg re "$re" 'add[]
        | ((.title // .name // "") + "\n" + (.body // "")) as $t
        | select($t | test($re; "i"))
        | "\(.html_url) :: \([$t | match(".{0,60}(?:" + $re + ").{0,60}"; "gi").string] | .[:3] | join(" | "))"' \
        "$api/$1.json"
}
for s in issues comments review-comments reviews releases; do show "$s"; done

[ -d "$git" ] || exit 1
cd "$git" || exit 1
skip=(':!*lock*' ':!*LICENSE*')
t=$(mktemp -d) && trap 'rm -rf "$t"' EXIT

git grep -nIiP "$re" HEAD -- "${skip[@]}" | cut -c1-240 >"$t/1" &
git log --all --format='%h %cs %S %s' --source -i -P --grep="$re" >"$t/2" &
# -G takes no PCRE, so match the added and removed lines ourselves.
git log HEAD --no-merges --format='@@@ %h %cs %s' -p -U0 -- "${skip[@]}" |
    RE=$re perl -ne 'if (/^\@\@\@ (.*)/) { $c = $1; $seen = 0 }
        elsif (!$seen && /^[+-](?![+-]{2} )/ && /$ENV{RE}/i) { print "$c\n"; $seen = 1 }' >"$t/3" &
for tag in $(git tag --sort=-creatordate | head -12); do
    git grep -lIiP "$re" "$tag" -- "${skip[@]}"
done >"$t/4" &
wait
i=0
for title in "current tree (default branch)" "commit messages (all refs)" \
    "commits whose diff matches (default branch)" "files in the newest 12 tags"; do
    i=$((i + 1))
    echo "== $title: $(wc -l <"$t/$i")"
    head -60 "$t/$i"
done
