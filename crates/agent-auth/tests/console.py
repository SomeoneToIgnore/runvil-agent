"""Offline console regression tests. Run with Python, Playwright and Chrome installed."""

import unittest
from pathlib import Path

from playwright.sync_api import sync_playwright


class ConsoleTest(unittest.TestCase):
    def setUp(self):
        runtime = sync_playwright().start()
        self.addCleanup(runtime.stop)
        browser = runtime.chromium.launch(channel="chrome")
        self.addCleanup(browser.close)
        self.page = browser.new_page()
        self.page.set_default_timeout(3000)
        self.providers = [self.provider("alpha")]
        self.page.route("**/*", self.respond)
        self.page.goto("http://console.test/")

    def respond(self, route):
        if route.request.url.endswith("/api/status"):
            route.fulfill(json={"providers": self.providers, "roles": {}, "focus": "alpha"})
        elif route.request.url.endswith("/api/custom-endpoints"):
            provider = self.provider(route.request.post_data_json["id"])
            self.providers.append(provider)
            route.fulfill(json={"status": provider})
        elif route.request.url.endswith("/api/models"):
            route.fulfill(json={"providers": [
                {"display_name": "Example", "error": "Unavailable"}
            ]})
        elif route.request.url == "http://console.test/":
            route.fulfill(path=Path(__file__).parents[1] / "src/ui.html")
        else:
            route.abort()

    @staticmethod
    def provider(name):
        return dict(id=name, category="local", display_name=name.title(),
                    key_env="API_KEY", url_env="URL", source="unset",
                    effective_base_url="https://example.test/v1")

    def assert_focused(self, name):
        row = self.page.locator("#row-" + name)
        self.assertEqual(row.locator(".row-summary").get_attribute("aria-expanded"), "true")
        row.locator("input.key-input:focus").wait_for()

    def test_server_focus(self):
        self.assert_focused("alpha")

    def create_endpoint(self, name="beta"):
        self.page.locator("#addCustomTopBtn").click()
        self.page.locator("#custId").fill(name)
        self.page.locator("#custUrl").fill("https://beta.test/v1")
        self.page.locator("#saveCustomBtn").click()
        self.assert_focused(name)

    def test_provider_id_matching_object_property(self):
        self.create_endpoint("constructor")

    def test_custom_focus(self):
        self.create_endpoint()

    def test_custom_focus_from_filtered_roles(self):
        self.page.locator("#searchInput").fill("alpha")
        self.page.locator('[data-filter="roles"]').click()
        self.page.locator(".row-top .chip").wait_for()
        self.create_endpoint()

    def test_role_and_discovery_headers(self):
        self.page.locator('[data-filter="roles"]').click()
        self.page.locator(".row-top .chip").wait_for()
        for selector in [".row-top", ".row-identity"]:
            headers = self.page.locator(selector)
            self.assertGreater(headers.count(), 1)
            for header in headers.all():
                layout = header.evaluate("""el => {
                    const {display, alignItems} = getComputedStyle(el);
                    return [display, alignItems];
                }""")
                self.assertEqual(layout, ["flex", "center"])


if __name__ == "__main__":
    unittest.main()
