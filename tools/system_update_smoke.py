"""Check Software Update from server discovery through a hosted fixture job."""
import json
import time
from desktop_fixture import Desktop, Peer, ROOT, expect


def main():
    out = ROOT / "artifacts/system-update" / str(time.time_ns())
    with Peer(out) as peer:
        config = peer.config([peer.profile("Software update fixture")], out)
        with Desktop(out, config) as app:
            app.connect()
            app.application("Settings")
            settings = app.page.locator(".desktop-settings-page")
            tabs = settings.locator(".desktop-settings-tabs button")
            expect(tabs.nth(-2)).to_have_accessible_name("Software Update")
            expect(tabs.last).to_have_accessible_name("About")
            tabs.nth(-2).click()
            refresh = settings.get_by_role("button", name="Refresh", exact=True)
            expect(refresh).to_have_text("")
            expect(settings.get_by_text("http://archive.ubuntu.com/ubuntu/", exact=True)).to_be_visible()
            section = settings.locator(".desktop-settings-group").filter(
                has=app.page.get_by_role("button", name="Refresh", exact=True))
            header = section.locator(":scope > .settings-card-heading")
            card = section.locator(":scope > .desktop-settings-card")
            expect(header.get_by_text("Software Update", exact=True)).to_be_visible()
            expect(header.get_by_role("button", name="Refresh")).to_be_visible()
            button_box, card_box = refresh.bounding_box(), card.bounding_box()
            assert button_box["y"] + button_box["height"] <= card_box["y"] + 1
            assert abs(button_box["x"] + button_box["width"] - card_box["x"] - card_box["width"]) <= 1
            update_row = card.get_by_role("button", name="Update installed packages").locator("..")
            expect(update_row).to_have_css("border-top-style", "solid")
            mirror = settings.locator(".desktop-settings-group").filter(has_text="Current archive")
            expect(mirror.locator(":scope > .settings-card-heading")).to_have_text("Package mirror")
            app.screenshot("software-update.png")
            settings.get_by_role("button", name="Use Tsinghua mirror").click()
            dialog = app.page.get_by_role("dialog", name="Use Tsinghua mirror")
            expect(dialog.get_by_text("Verify the selected mirror", exact=False)).to_be_visible()
            dialog.get_by_role("button", name="Run operation").click()
            status = app.page.get_by_role("dialog", name="Operation status")
            expect(status.get_by_text("Running", exact=True)).to_be_visible(timeout=20000)
            expect(status.get_by_role("progressbar")).to_have_count(0)
            expect(status.locator(".modal-footer button")).to_have_count(0)
            close_status = status.get_by_role("button", name="Close dialog", exact=True)
            expect(status.get_by_text("Succeeded", exact=True)).to_be_visible(timeout=45000)
            close_status.click()
            expect(settings.get_by_text("Use Tsinghua mirror · Succeeded")).to_be_visible()
            latest = settings.locator(".desktop-settings-group").filter(has_text="Use Tsinghua mirror · Succeeded")
            expect(latest.locator(":scope > .settings-card-heading")).to_have_text("Latest operation")
            settings.get_by_role("button", name="View progress").click()
            expect(status.get_by_text("Succeeded", exact=True)).to_be_visible()
            close_status.click()
            settings.get_by_role("button", name="Update installed packages").click()
            dialog = app.page.get_by_role("dialog", name="Update installed packages")
            (peer.root / "task-observation.json").write_text(json.dumps({
                "output": "pmstatus:curl:amd64:40:Unpacking curl\n"
            }))
            dialog.get_by_role("button", name="Run operation").click()
            expect(status.get_by_text("40% · Unpacking curl", exact=True)).to_be_visible(timeout=20000)
            expect(status.get_by_role("progressbar", name="Software Update")).to_be_visible()
            expect(status.get_by_text("Succeeded", exact=True)).to_be_visible(timeout=45000)
            close_status.click()
            (peer.root / "no-python3").touch()
            refresh.click()
            expect(settings.get_by_text("Install Python 3 on the server to switch APT mirrors.")).to_be_visible()
            expect(settings.get_by_role("button", name="Update installed packages")).to_be_enabled()
            (peer.root / "installer-unsupported").touch()
            settings.get_by_role("button", name="Refresh", exact=True).click()
            expect(settings.get_by_text("Package updates are unavailable for this distribution.")).to_be_visible()
            expect(settings.get_by_role("button", name="Update installed packages")).to_have_count(0)


if __name__ == "__main__":
    main()
