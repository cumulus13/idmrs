"""python -m unittest discover -s python/tests   (with the built wheel installed)"""
import json
import os
import sys
import tempfile
import time
import unittest
import urllib.request

import idmrs


class Module(unittest.TestCase):
    def test_server_client_watcher(self):
        got = []

        def download(req):
            if "fail" in req["url"]:
                raise RuntimeError("rejected")
            got.append(req)

        with tempfile.TemporaryDirectory() as tmp:
            server = idmrs.AgentServer(port=0, token="t", downloader=download, log_dir=tmp,
                                       settings_file=os.path.join(tmp, "panel.json"))
            with server:
                client = idmrs.AgentClient("127.0.0.1:%d" % server.port, "t")
                ids = client.send(["http://h/a.bin", "http://h/fail.bin"], cookie={"a": "1", "b": "2"}, path="x")
                time.sleep(0.5)
                self.assertEqual(client.state(ids[0]), "sent")
                self.assertEqual(client.state(ids[1]), "failed")
                self.assertIn("rejected", client.job(ids[1])["error"])
                self.assertEqual((got[0]["cookie"], got[0]["lflag"]), ("a=1; b=2", 1))
                with open(os.path.join(tmp, "1.log"), "w") as f:
                    f.write("Url http://h/a.bin\nDownload complete.\n")
                done = client.wait(ids[:1], timeout=20)
                self.assertEqual(done[ids[0]]["state"], "complete")
                self.assertEqual(len(client.jobs()), 2)
                self.assertEqual(client.clear(), 2)
                with self.assertRaises(idmrs.AgentError) as ctx:
                    idmrs.AgentClient(client_url(server), "wrong").jobs()
                self.assertEqual(ctx.exception.code, 401)
                with self.assertRaises(ValueError):
                    client.send("http://h/x", nope=1)
                health = json.load(urllib.request.urlopen(client_url(server) + "/health"))
                self.assertEqual(health["version"], idmrs.__version__)
            self.assertIsNone(server.port)

    def test_watcher(self):
        with tempfile.TemporaryDirectory() as tmp:
            watcher = idmrs.LogWatcher(tmp, 0.1)
            self.assertTrue(watcher.start())
            with open(os.path.join(tmp, "1.log"), "w") as f:
                f.write("Url http://h/w.bin\ntime 1, speed 2, downl 3\nDownload complete.\n")
            status = watcher.wait_final("http://h/w.bin", timeout=10)
            self.assertEqual((status["state"], status["downloaded"]), ("complete", 3))
            watcher.stop()

    @unittest.skipIf(sys.platform == "win32", "needs a machine without IDM")
    def test_no_com(self):
        with self.assertRaises(idmrs.IdmError):
            idmrs.send_link("http://h/a")


def client_url(server):
    return "http://127.0.0.1:%d" % server.port


if __name__ == "__main__":
    unittest.main()
