"""Tests for check-profile.py: a profile that does not fit the phone daemon
is refused before a bundle is made with it."""

import datetime
import hashlib
import importlib.util
import pathlib
import unittest

spec = importlib.util.spec_from_file_location(
    "check_profile", pathlib.Path(__file__).with_name("check-profile.py"))
check_profile = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check_profile)

NOW = datetime.datetime(2027, 1, 1)
APP, CONTAINER = "net.gotempest.companion", "iCloud.net.gotempest.Mobile"
CERTIFICATE = b"a certificate"
OURS = {hashlib.sha1(CERTIFICATE).hexdigest().upper()}


def profile(**changes):
    entitlements = {
        "com.apple.application-identifier": f"TEAM.{APP}",
        "com.apple.developer.icloud-services": "*",
        "com.apple.developer.icloud-container-identifiers": [CONTAINER],
        "com.apple.developer.icloud-container-environment": ["Production", "Development"],
    }
    entitlements.update(changes.pop("entitlements", {}))
    return {
        "TeamIdentifier": ["TEAM"],
        "ProvisionsAllDevices": True,
        "Entitlements": entitlements,
        "ExpirationDate": datetime.datetime(2027, 12, 29),
        "DeveloperCertificates": [CERTIFICATE],
        **changes,
    }


class Problem(unittest.TestCase):
    def found(self, given, certificates=OURS):
        return check_profile.problem(given, APP, CONTAINER, certificates, NOW)

    def test_one_that_fits(self):
        self.assertIsNone(self.found(profile()))
        one = {"com.apple.developer.icloud-container-environment": "Production"}
        self.assertIsNone(self.found(profile(entitlements=one)))

    def test_what_does_not_fit_is_named(self):
        other = {"com.apple.application-identifier": "TEAM.net.gotempest.Mobile"}
        self.assertIn("not TEAM.net.gotempest.companion", self.found(profile(entitlements=other)))
        elsewhere = {"com.apple.developer.icloud-container-identifiers": ["iCloud.other"]}
        self.assertIn("container", self.found(profile(entitlements=elsewhere)))
        no_cloud = {"com.apple.developer.icloud-services": []}
        self.assertIn("CloudKit", self.found(profile(entitlements=no_cloud)))
        testing = {"com.apple.developer.icloud-container-environment": "Development"}
        self.assertIn("production", self.found(profile(entitlements=testing)))
        self.assertIn("Developer ID", self.found(profile(ProvisionsAllDevices=False)))
        self.assertIn("expired", self.found(profile(ExpirationDate=NOW)))
        self.assertIn("certificate", self.found(profile(), certificates={"00"}))


if __name__ == "__main__":
    unittest.main()
