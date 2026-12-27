# idmrs (Python)

Python bindings for [idmrs](https://github.com/cumulus13/idmrs), written in Rust with PyO3.
One `abi3` wheel per platform works on CPython 3.9+.

```
pip install idmrs
```

```python
import idmrs

# local IDM (Windows)
idmrs.send_link("https://host/file.zip", path=r"D:\Downloads", add_only=True)

# through an agent (any OS)
client = idmrs.AgentClient("192.168.1.10:8899", token="SECRET")
ids = client.send("https://host/big.iso", path=r"D:\ISO")
print(client.wait(ids, timeout=3600))

# agent server with web panel (Windows; elsewhere pass a `downloader` callable)
idmrs.AgentServer(port=8899).serve_forever()
```
