#!/bin/zsh
set -euo pipefail
export GIT_HTTP_LOW_SPEED_LIMIT=1000 GIT_HTTP_LOW_SPEED_TIME=30

notes=${1:?usage: scripts/release.sh NOTES_FILE}
[[ -s $notes ]] || { echo "release notes $notes are empty or missing" >&2; exit 1; }
repo=betterCallHex/pressure-guard
tap=betterCallHex/homebrew-tap
formula=Formula/pressure-guard.rb

git fetch -q origin main --tags
version=$(git show origin/main:Cargo.toml | sed -n 's/^version = "\(.*\)"/\1/p' | head -1)
tag=v$version
if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
    echo "$tag is already tagged: bump Cargo.toml in a PR first" >&2
    exit 1
fi

git tag "$tag" origin/main
git push -q origin "$tag"
gh release create "$tag" --repo $repo --title "$tag" --notes-file "$notes"

sha=$(curl -fsSL "https://github.com/$repo/archive/refs/tags/$tag.tar.gz" | shasum -a 256 | cut -d' ' -f1)
current=$(gh api "repos/$tap/contents/$formula")
updated=$(print -r -- "$current" | jq -r .content | base64 -d \
    | sed -E -e "s#/tags/v[0-9.]+\.tar\.gz#/tags/$tag.tar.gz#" -e "s#sha256 \"[0-9a-f]+\"#sha256 \"$sha\"#")
gh api -X PUT "repos/$tap/contents/$formula" --silent \
    -f message="pressure-guard $version" \
    -f content="$(print -r -- "$updated" | base64)" \
    -f sha="$(print -r -- "$current" | jq -r .sha)"

git -C "$(brew --repository bettercallhex/tap)" pull -q --ff-only
HOMEBREW_NO_AUTO_UPDATE=1 brew upgrade bettercallhex/tap/pressure-guard
brew services restart pressure-guard
sleep 3
pressure-guard status
