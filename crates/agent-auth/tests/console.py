"""Offline Chrome tests. Set RUNVIL_CONSOLE_BIN to a local build for the catalog test."""

import json
import os
import subprocess
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

from playwright.sync_api import expect, sync_playwright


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


@unittest.skipUnless(os.environ.get("RUNVIL_CONSOLE_BIN"), "requires a local Agent build")
class CatalogTest(unittest.TestCase):
    """Use the real compiled catalog, isolated vault and a loopback Hub."""

    def test_catalog_and_hub_credentials(self):
        binary = Path(os.environ["RUNVIL_CONSOLE_BIN"]).resolve(strict=True)
        env = {k: v for k, v in os.environ.items()
               if k.upper() in {"SYSTEMROOT", "PATH", "TMP", "TEMP", "WINDIR"}}
        env["RUNVIL_CREDENTIALS_DIR"] = self.enterContext(tempfile.TemporaryDirectory())
        catalog = json.loads(subprocess.check_output(
            [binary, "auth", "status", "--json"], env=env, timeout=10))["providers"]
        requests = []

        class Hub(BaseHTTPRequestHandler):
            def do_GET(self):
                requests.append((self.path, self.headers.get("Authorization")))
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"name":"fixture","type":"user"}')

        hub = self.enterContext(HTTPServer(("127.0.0.1", 0), Hub))
        threading.Thread(target=hub.serve_forever, daemon=True).start()
        self.addCleanup(hub.shutdown)
        mirror = f"http://127.0.0.1:{hub.server_port}/hub"
        server = subprocess.Popen([binary, "auth", "--no-open", "--focus", "hf"],
                                  env=env, stderr=subprocess.PIPE, text=True)
        self.addCleanup(server.stderr.close)
        self.addCleanup(server.wait, timeout=5)
        self.addCleanup(server.terminate)
        self.assertIn("listening at", server.stderr.readline())
        url = server.stderr.readline().strip()
        runtime = self.enterContext(sync_playwright())
        browser = runtime.chromium.launch(channel="chrome")
        self.addCleanup(browser.close)
        page = browser.new_page()
        page.set_default_timeout(5000)
        page.goto(url)
        row = page.locator("#row-huggingface")
        expect(row.locator(".key-input")).to_be_focused()
        self.assertCountEqual(page.locator(".prov-title").all_text_contents(),
                              [p["display_name"] for p in catalog])
        page.locator('[data-filter="tools"]').click()
        expect(row).to_contain_text("HF_TOKEN")
        expect(row).to_contain_text("HF_ENDPOINT")
        expect(row.locator(".url-input")).to_have_value("https://huggingface.co")
        expect(row.locator(".drawer-link")).to_have_attribute(
            "href", "https://huggingface.co/settings/tokens")
        token = "hf_synthetic_test_1234"
        test = row.get_by_role("button", name="Test", exact=True)
        save = row.get_by_role("button", name="Save", exact=True)
        row.locator(".url-input").fill("")
        row.locator(".key-input").fill(token)
        expect(test).to_be_disabled()
        expect(save).to_be_disabled()
        row.locator(".url-input").fill(mirror)
        save.click()
        expect(row.locator(".chip-mono")).to_have_text("hf_…1234")
        expect(row.locator(".key-input")).to_have_value("")
        expect(row.locator(".probe-msg--ok")).to_be_visible()
        with page.expect_response("**/huggingface/verify"):
            test.click()
        self.assertEqual(requests, [("/hub/api/whoami-v2", "Bearer " + token)] * 2)
        row.locator(".url-input").fill(mirror + "/other")
        expect(test).to_be_disabled()
        save.click()
        expect(row).to_contain_text("Saved for another URL")
        expect(row.locator(".chip-mono")).to_have_text("-")
        expect(row.locator(".probe-msg--ok")).to_have_count(0)
        expect(test).to_be_disabled()
        row.get_by_role("button", name="Remove", exact=True).click()
        expect(row).not_to_contain_text("Saved for another URL")
        expect(row.locator(".url-input")).to_have_value(mirror + "/other")
        self.assertEqual(len(requests), 2)
        page.locator("#doneTopBtn").click()
        self.assertEqual(server.wait(timeout=5), 0)

        # Verification and persistence must agree even when HF_ENDPOINT
        # overrides a different saved URL for only the first invocation.
        subprocess.run([binary, "auth", "set", "hf", "--stdin", "--verify"],
                       env=dict(env, HF_ENDPOINT=mirror), check=True, timeout=10,
                       input=token + "\n", text=True, capture_output=True)
        subprocess.run([binary, "auth", "test", "hf"], env=env, check=True,
                       timeout=10, capture_output=True)
        self.assertEqual(requests, [("/hub/api/whoami-v2", "Bearer " + token)] * 4)
        models = subprocess.check_output(
            [binary, "models", "--provider", "hf", "--json"], env=env, timeout=10)
        self.assertEqual(json.loads(models), [])


if __name__ == "__main__":
    unittest.main()
