#!/usr/bin/env python3
"""Check that a provisioning profile fits the phone daemon.

usage: check-profile.py PROFILE_PLIST APP_ID ICLOUD_CONTAINER SIGN_IDENTITY

PROFILE_PLIST is the profile as `security cms -D` decodes it. Prints the
team's id when everything fits; otherwise says what does not and exits 1.
Used by scripts/bundle.sh.
"""

import datetime
import hashlib
import plistlib
import re
import subprocess
import sys

# A release made this close to the end is worth a word.
SOON = datetime.timedelta(days=60)


def problem(profile, app_id, container, certificates, now):
    """What is wrong with `profile`, or None. `certificates` are the SHA-1
    hashes the signing identity may be."""
    team = (profile.get("TeamIdentifier") or [""])[0]
    allowed = profile.get("Entitlements", {})
    named = allowed.get("com.apple.application-identifier") or allowed.get("application-identifier")
    if named != f"{team}.{app_id}":
        return f"it is for {named}, not {team}.{app_id}"
    if not profile.get("ProvisionsAllDevices"):
        return "it is not a Developer ID profile, so it works only on registered Macs"
    services = allowed.get("com.apple.developer.icloud-services") or []
    if services != "*" and "CloudKit" not in services:
        return "it does not allow CloudKit"
    if container not in (allowed.get("com.apple.developer.icloud-container-identifiers") or []):
        return f"it does not allow the container {container}"
    environment = allowed.get("com.apple.developer.icloud-container-environment") or []
    if "Production" not in ([environment] if isinstance(environment, str) else environment):
        return "it does not allow CloudKit's production environment"
    if profile["ExpirationDate"] <= now:
        return f"it expired on {profile['ExpirationDate']:%Y-%m-%d}"
    holds = {hashlib.sha1(der).hexdigest().upper() for der in profile.get("DeveloperCertificates", [])}
    if not holds & certificates:
        return "it does not name the certificate this is signed with; make a new one for it"
    return None


def certificates_of(identity):
    """The SHA-1 hashes of the identities in the keychain `identity` may mean:
    a hash itself, or part of a certificate's name, as codesign takes it."""
    if re.fullmatch(r"[0-9A-Fa-f]{40}", identity):
        return {identity.upper()}
    listed = subprocess.run(
        ["/usr/bin/security", "find-identity", "-v", "-p", "codesigning"],
        capture_output=True, text=True, check=True).stdout
    found = re.findall(r'([0-9A-F]{40}) "(.*)"', listed)
    return {sha1 for sha1, name in found if identity in name}


def main():
    path, app_id, container, identity = sys.argv[1:]
    with open(path, "rb") as file:
        profile = plistlib.load(file)
    now = datetime.datetime.now(datetime.timezone.utc).replace(tzinfo=None)
    wrong = problem(profile, app_id, container, certificates_of(identity), now)
    if wrong:
        sys.exit(f"The phone daemon's provisioning profile cannot be used: {wrong}")
    left = profile["ExpirationDate"] - now
    if left < SOON:
        print(f"warning: the phone daemon's provisioning profile expires in {left.days} days",
              file=sys.stderr)
    print(profile["TeamIdentifier"][0])


if __name__ == "__main__":
    main()
