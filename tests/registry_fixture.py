"""Disposable real server shared by package client conformance tests."""
import socket
import subprocess
import time
from urllib import request


class Registry:
    def __init__(self, root, binary):
        self.binary = binary
        self.root = root
        self.data = root / "data"
        self.process = None
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.host = "127.0.0.1:" + str(sock.getsockname()[1])
        self.url = "http://" + self.host
        self.local("init")

    def local(self, command, *args):
        subprocess.run([self.binary / "onepackd", command, "--data-dir", self.data, *args],
                       check=True, stdout=subprocess.DEVNULL, timeout=45)

    def start(self, *options, env=None):
        self.log = (self.root / "server.log").open("ab")
        self.process = subprocess.Popen(
            [self.binary / "onepackd", "serve", "--data-dir", self.data, "--listen", self.host,
             "--public-url", self.url, "--min-free-space-mib", "0", *options], env=env,
            stdout=self.log, stderr=self.log)
        for _ in range(100):
            try:
                with request.urlopen(self.url + "/readyz", timeout=1) as resp:
                    if resp.status == 200:
                        return
            except OSError:
                time.sleep(.1)
        raise RuntimeError("server startup failed")

    def stop(self):
        if self.process:
            self.process.terminate()
            self.process.wait(timeout=10)
            self.log.close()
            self.process = None

    def recover(self):
        backup = self.root / "backup"
        self.local("backup", "--output", backup)
        self.stop()
        self.data = self.root / "restored"
        self.local("restore", "--from", backup)
        self.local("check")
        self.start()
