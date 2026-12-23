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
        self.page.route("**/*", self.respond)
        self.page.goto("http://console.test/")

    def respond(self, route):
        if route.request.url.endswith("/api/status"):
            route.fulfill(json={"providers": [], "roles": {}})
        elif route.request.url.endswith("/api/models"):
            route.fulfill(json={"providers": [
                {"display_name": "Example", "error": "Unavailable"}
            ]})
        elif route.request.url == "http://console.test/":
            route.fulfill(path=Path(__file__).parents[1] / "src/ui.html")
        else:
            route.abort()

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
