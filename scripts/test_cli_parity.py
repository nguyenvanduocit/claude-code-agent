"""Offline regression tests for cli-parity.py."""
import runpy
import unittest
from pathlib import Path

parity = runpy.run_path(str(Path(__file__).with_name("cli-parity.py")))

# Keep fixtures independent of the SDK so real compatibility gaps still reach the report.
DECLARATIONS = """
declare type SDKControlUpdateSettingsRequest = {
    source: 'localSettings';
};
declare type SDKControlInitializeResponse = {
    settings_applied?: boolean;
};
declare type SDKControlPermissionRequest = {
};
declare type SDKPermissionDenial = {
};
"""

SESSION = """
pub enum SettingsSource {
    LocalSettings,
}
impl Session {
    pub async fn update_settings_for(&self, source: SettingsSource) {
    }
    pub async fn spawn_with_settings_delivery() {
        cmd.arg("--initialize-fields=settings");
    }
    pub(crate) async fn connect() {
        body["settings"] = settings;
        if session.settings_applied() != Some(true) { return; }
    }
}
impl Session {
    pub fn settings_applied(&self) -> Option<bool> {
        self.initialize_response()?.get("settings_applied")?.as_bool()
    }
}
"""

OTHER = """
impl Simulator {
    pub async fn connect(&self) {
    }
}
impl Session {
    pub fn unrelated(&self) {
    }
}
"""


class SessionParity(unittest.TestCase):
    def test_file_order(self):
        for rust in (OTHER + SESSION, SESSION + OTHER):
            self.assertTrue(parity["request_covered"](rust, "initialize", "settings"))
            self.assertEqual(list(parity["contract_gaps"](DECLARATIONS, rust)), [])

    def test_missing_delivery(self):
        for token in ('body["settings"]', '--initialize-fields=settings'):
            with self.subTest(token=token):
                rust = SESSION.replace(token, "missing")
                self.assertFalse(parity["request_covered"](rust, "initialize", "settings"))

    def test_missing_acknowledgement(self):
        for token in ('get("settings_applied")', "session.settings_applied()"):
            with self.subTest(token=token):
                rust = SESSION.replace(token, "missing")
                self.assertEqual(list(parity["contract_gaps"](DECLARATIONS, rust)),
                                 ["initialize.response.settings_applied"])

    def test_capabilities_join_both_lists(self):
        lines = ['not json',
                 '{"type":"control_response","response":{"response":{"capabilities":["b_v1"]}}}',
                 '{"type":"system","subtype":"init","capabilities":["a_v1","b_v1"]}']
        self.assertEqual(parity["capabilities_in"](lines), ["a_v1", "b_v1"])
        self.assertIsNone(parity["capabilities_in"](lines[:2]))


if __name__ == "__main__":
    unittest.main()
