#!/bin/sh
# Lists what is inside a container image and checks it for known vulnerabilities.
#
# Writes an SBOM of the image (a list of every package inside it, in CycloneDX format), scans
# that SBOM with Trivy, and refuses the image if it has any critical finding, or any high finding
# that has a fix, that .github/vulnerability-exceptions.trivyignore does not accept. Rust crates
# are found because the images are built with cargo-auditable, which records them in each binary.
#
# Trivy runs from the image pinned in deploy/trivy.image, so the scan is the same on a laptop and
# in the release workflow. The image to scan must be in the local Docker daemon (pull it first);
# it is handed to Trivy as a saved archive, so Trivy needs neither registry credentials nor the
# Docker socket.
#
# Usage: deploy/scan-image.sh IMAGE OUTPUT_DIRECTORY
#
# Writes to OUTPUT_DIRECTORY:
#   sbom.cdx.json         the SBOM, which the release attaches to the image
#   vulnerabilities.json  Trivy's high and critical findings, after the exceptions
#   blocking.md           a Markdown table of the findings that block the image
#
# Exits 0 when nothing blocks the image, 1 when something does, and 2 when the scan could not
# run for any other reason (a Docker or Trivy failure, or an exceptions file with an entry that
# lacks a reason or a valid expiry date). Only 1 means vulnerabilities were found.
set -eu

# Any exit other than 0, or 1 for blocking findings, becomes 2, so a failure of Docker, Trivy, or
# this script under `set -e` is never mistaken for a finding. Also removes the work directory.
found_blocking=no
work=""
# shellcheck disable=SC2329 # called from the EXIT trap below
finish() {
  if [ -n "$work" ]; then
    rm -rf "$work"
  fi
  if [ "$1" -ne 0 ] && [ "$found_blocking" = no ]; then
    exit 2
  fi
  exit "$1"
}
trap 'finish "$?"' EXIT

if [ "$#" -ne 2 ]; then
  echo "usage: $0 IMAGE OUTPUT_DIRECTORY" >&2
  exit 2
fi
image="$1"
output="$2"

root="$(cd "$(dirname "$0")/.." && pwd)"
scanner="$(tr -d '[:space:]' < "$root/deploy/trivy.image")"
exceptions="$root/.github/vulnerability-exceptions.trivyignore"

# Every exception is "ID exp:YYYY-MM-DD" with a real calendar date, directly below a
# "# Reason: ..." comment that says something.
if ! awk '
  # Whether year-month-day is a date that exists, such as 2028-02-29 but not 2027-02-29.
  function real_date(year, month, day,    length_of) {
    if (month < 1 || month > 12 || day < 1) return 0
    length_of = substr("312831303130313130313031", 2 * month - 1, 2) + 0
    if (month == 2 && ((year % 4 == 0 && year % 100 != 0) || year % 400 == 0)) length_of = 29
    return day <= length_of
  }
  /^[[:space:]]*$/ { previous = ""; next }
  /^#/ { previous = $0; next }
  {
    if ($0 !~ /^[A-Za-z0-9][A-Za-z0-9_.:-]* exp:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]$/) {
      printf "line %d must be an ID and an expiry date, such as CVE-2026-12345 exp:2027-03-31: %s\n", NR, $0
      bad = 1
    } else if (!real_date(substr($0, length($0) - 9, 4) + 0, substr($0, length($0) - 4, 2) + 0,
                          substr($0, length($0) - 1, 2) + 0)) {
      printf "line %d has an expiry date that does not exist: %s\n", NR, $0
      bad = 1
    } else if (previous !~ /^# Reason:[[:space:]]*[^[:space:]]/) {
      printf "line %d needs a \"# Reason: ...\" comment directly above it: %s\n", NR, $0
      bad = 1
    }
    previous = $0
  }
  END { exit bad }
' "$exceptions" >&2; then
  echo "refusing to scan: fix $exceptions" >&2
  exit 2
fi

if ! docker image inspect "$image" > /dev/null 2>&1; then
  echo "$image is not in the local Docker daemon; pull or build it first" >&2
  exit 2
fi

mkdir -p "$output"
output="$(cd "$output" && pwd)"
# Inside the output directory rather than the system's temporary directory, which Docker Desktop
# may not share with its containers.
work="$(mktemp -d "$output/.scan.XXXXXX")"
cp "$exceptions" "$work/exceptions.trivyignore"
docker save --output "$work/image.tar" "$image"

# Runs Trivy with the work directory mounted read-only; Trivy writes its results to standard
# output, and its vulnerability database only inside the container, which is removed afterwards.
trivy() {
  docker run --rm --volume "$work:/work:ro" "$scanner" --cache-dir /tmp/trivy --quiet "$@"
}

# Listing the packages needs no vulnerability database; the scan below downloads it.
if ! trivy image --input /work/image.tar --format cyclonedx > "$work/sbom-unnamed.cdx.json"; then
  echo "could not list the packages in $image" >&2
  exit 2
fi
# The archive's path is all Trivy knows of the image's name; record the image itself instead.
jq --arg image "$image" '.metadata.component.name = $image' "$work/sbom-unnamed.cdx.json" \
  > "$work/sbom.cdx.json"
cp "$work/sbom.cdx.json" "$output/sbom.cdx.json"

if ! trivy sbom /work/sbom.cdx.json --scanners vuln --severity HIGH,CRITICAL \
  --ignorefile /work/exceptions.trivyignore --format json > "$output/vulnerabilities.json"; then
  echo "could not scan $image for vulnerabilities" >&2
  exit 2
fi

# A finding blocks the image when it is critical, or high with a fixed version available.
blocking="$(jq --raw-output '
  [.Results[]? | .Target as $target | .Vulnerabilities[]?
    | select(.Severity == "CRITICAL" or (.Severity == "HIGH" and (.FixedVersion // "") != ""))
    | [.VulnerabilityID, .PkgName, .InstalledVersion, (.FixedVersion // "none"), .Severity,
       ((.Title // "") | gsub("[|\n]"; " "))]]
  | unique
  | .[] | "| " + join(" | ") + " |"
' "$output/vulnerabilities.json")"

if [ -z "$blocking" ]; then
  : > "$output/blocking.md"
  echo "$image: no blocking findings"
  exit 0
fi
{
  echo "| ID | Package | Installed | Fixed in | Severity | Title |"
  echo "| --- | --- | --- | --- | --- | --- |"
  printf '%s\n' "$blocking"
} > "$output/blocking.md"
echo "$image: blocking findings:" >&2
cat "$output/blocking.md" >&2
found_blocking=yes
exit 1
