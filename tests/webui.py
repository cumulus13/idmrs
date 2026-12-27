#!/usr/bin/env python3
"""Browser test of the web panel.

    cargo build --example mock_agent
    python3 tests/webui.py [SCREENSHOT_DIR]      (needs: playwright + chromium)
"""
import os, socket, subprocess, sys, tempfile, time
from playwright.sync_api import sync_playwright, expect

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
shots = sys.argv[1] if len(sys.argv) > 1 else None
tmp = tempfile.mkdtemp()
with socket.socket() as s:
    s.bind(('127.0.0.1', 0))
    port = s.getsockname()[1]
agent = subprocess.Popen([ROOT + '/target/debug/examples/mock_agent', str(port), tmp, tmp + '/jobs.json', '',
                          tmp + '/panel.json'], stdout=subprocess.DEVNULL)
problems = []
try:
    time.sleep(0.7)
    with sync_playwright() as p:
        browser = p.chromium.launch()
        page = browser.new_page(viewport={'width': 1280, 'height': 900})
        page.on('pageerror', lambda e: problems.append(str(e)))
        page.on('console', lambda m: m.type == 'error' and problems.append(m.text))
        page.on('dialog', lambda d: d.accept())
        page.goto('http://127.0.0.1:%d/' % port)
        expect(page.locator('#app')).to_be_visible()

        page.click('#q-pause')
        expect(page.locator('#q-pause')).to_contain_text('Resume')
        page.click('#add')
        page.fill('#a-urls', 'http://h/ubuntu.iso\nhttp://h/second.zip\nhttp://h/<img src=x onerror=alert(1)>')
        page.click('#form-add .primary')
        expect(page.locator('#rows tr')).to_have_count(3)
        expect(page.locator('#rows img')).to_have_count(0)          # markup stays text
        page.locator('#rows tr', has_text='second.zip').locator('input').check()
        page.click('[data-act=top]')
        expect(page.locator('#rows tr').first).to_contain_text('second.zip')
        page.click('[data-act=hold]')
        expect(page.locator('#rows tr', has_text='second.zip')).to_contain_text('held')
        page.click('#q-pause')
        expect(page.locator('#rows tr', has_text='ubuntu.iso')).to_contain_text('sent')

        log = tmp + '/1.log'
        text = 'Adding file Url http://h/ubuntu.iso to file %s/ubuntu.iso\n' % tmp
        for i in range(1, 9):
            text += 'time %d, speed 1, downl %d\n' % (i, i * i * 400000)
            open(log, 'w').write(text)
            time.sleep(1.1)
        expect(page.locator('#rows tr', has_text='ubuntu.iso')).to_contain_text('downloading')
        expect(page.locator('#s-speed')).not_to_have_text('0 B/s')
        if shots:
            page.click('#theme'); page.click('#theme')               # auto -> light -> dark
            page.screenshot(path=shots + '/panel-dark.png', full_page=True)
            page.click('#theme'); page.click('#theme')
            page.screenshot(path=shots + '/panel-light.png', full_page=True)
        open(log, 'w').write(text + 'Download complete.\n')
        expect(page.locator('#rows tr', has_text='ubuntu.iso')).to_contain_text('complete')
        expect(page.locator('#toasts')).to_contain_text('Download complete')

        page.click('#purge')
        page.click('#form-purge .danger')
        expect(page.locator('#rows tr', has_text='ubuntu.iso')).to_have_count(0)
        page.click('[data-tab=events]')
        expect(page.locator('#events')).to_contain_text('ubuntu.iso')

        page.click('[data-tab=settings]')
        page.fill('[name=ntfy_topic]', 'my-topic')
        page.fill('[name=telegram_token]', 'SECRET-TOKEN')
        page.click('#form-notify .primary')
        expect(page.locator('[name=telegram_token]')).to_have_value('')
        expect(page.locator('[name=telegram_token]')).to_have_attribute('placeholder', 'saved (empty = keep)')
        page.fill('#p-new', 'panel-password')
        page.fill('#p-again', 'panel-password')
        page.click('#form-password .primary')
        expect(page.locator('#logout')).to_be_visible()
        page.click('#logout')
        expect(page.locator('#login')).to_be_visible()
        before = len(problems)
        page.fill('#l-pass', 'wrong-password')
        page.click('#form-login .primary')
        expect(page.locator('#l-error')).to_have_text('wrong password')
        del problems[before:]                                        # the expected 401
        page.fill('#l-pass', 'panel-password')
        page.click('#form-login .primary')
        expect(page.locator('#app')).to_be_visible()

        page.set_viewport_size({'width': 390, 'height': 800})
        page.click('[data-tab=downloads]')
        wide = page.evaluate('document.documentElement.scrollWidth > window.innerWidth')
        assert not wide, 'page scrolls sideways on a phone'
        if shots:
            page.screenshot(path=shots + '/panel-phone.png')
        browser.close()
finally:
    agent.kill()
if problems:
    sys.exit('browser errors: %s' % problems)
print('web panel: OK')
