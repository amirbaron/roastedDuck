"""SeaweedFS as upstream's S3 test server (`scripts/seaweedfs_s3.yml` of duckdb-httpfs),
without Docker: one owned loopback process with its own data directory. Needs boto3."""
import json
import os
from pathlib import Path
import socket
import subprocess
import time

import boto3
from botocore.config import Config

HOST = 'duckdb-minio.com'
ADMIN = ('duckdb_minio_admin', 'duckdb_minio_admin_password')
USER = ('minio_duckdb_user', 'minio_duckdb_user_password')
BUCKETS = ['test-bucket', 'test-bucket-2', 'test-bucket-public']


def free_port(limit=65535):
    """A free port. SeaweedFS also listens on each port + 10000."""
    while True:
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            port = sock.getsockname()[1]
        if port < limit - 10000:
            return port
        # The system hands out high ports; look below them.
        for port in range(20000 + os.getpid() % 20000, limit - 10000):
            try:
                for used in (port, port + 10000):
                    with socket.socket() as sock:
                        sock.bind(('127.0.0.1', used))
                return port
            except OSError:
                continue


class SeaweedFs:
    def __init__(self, weed, config, out):
        self.weed, self.config, self.out = (Path(path).resolve() for path in (weed, config, out))
        self.process = self.log = None

    def __enter__(self):
        (self.out / 'data').mkdir(parents=True, exist_ok=False)
        ports = []
        while len(ports) < 4:
            port = free_port()
            if all(abs(port - other) not in (0, 10000) for other in ports):
                ports.append(port)
            else:
                time.sleep(.01)
        master, volume, filer, self.port = ports
        env = {key: value for key, value in os.environ.items() if not key.startswith(('AWS_', 'DYLD_', 'WEED_'))}
        self.log = (self.out / 'server.log').open('w')
        # A test-sized server: small volumes, all of it on loopback.
        command = [self.weed, 'server', f'-dir={self.out / "data"}', '-ip=127.0.0.1', '-ip.bind=127.0.0.1',
                   '-master.volumeSizeLimitMB=1024', f'-master.port={master}', f'-volume.port={volume}',
                   '-volume.max=0', f'-filer.port={filer}', '-s3', f'-s3.port={self.port}',
                   f'-s3.domainName={HOST}', f'-s3.config={self.config}']
        try:
            self.process = subprocess.Popen(list(map(str, command)), env=env, stdout=self.log,
                                            stderr=subprocess.STDOUT)
            # The address requests are signed for: the tests reach the server under its name.
            self.client = boto3.client('s3', endpoint_url=f'http://127.0.0.1:{self.port}', region_name='eu-west-1',
                                       aws_access_key_id=ADMIN[0], aws_secret_access_key=ADMIN[1],
                                       config=Config(signature_version='s3v4', s3={'addressing_style': 'path'},
                                                     retries={'max_attempts': 1}))
            deadline = time.monotonic() + 60
            while True:
                if self.process.poll() is not None:
                    raise RuntimeError('SeaweedFS exited; see server.log')
                try:
                    self.client.create_bucket(Bucket=BUCKETS[0])
                    break
                except Exception:
                    if time.monotonic() > deadline:
                        raise
                    time.sleep(.3)
            for bucket in BUCKETS[1:]:
                self.client.create_bucket(Bucket=bucket)
            self.client.put_bucket_versioning(Bucket=BUCKETS[0], VersioningConfiguration={'Status': 'Enabled'})
            return self
        except BaseException:
            self.__exit__()
            raise

    def presigned(self, key):
        """A URL that names the server as the tests do."""
        client = boto3.client('s3', endpoint_url=f'http://{HOST}:9000', region_name='eu-west-1',
                              aws_access_key_id=ADMIN[0], aws_secret_access_key=ADMIN[1],
                              config=Config(signature_version='s3v4', s3={'addressing_style': 'path'}))
        return client.generate_presigned_url('get_object', Params={'Bucket': BUCKETS[0], 'Key': key},
                                             ExpiresIn=7 * 24 * 3600)

    def __exit__(self, *_):
        if self.process and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        if self.log:
            self.log.close()
        (self.out / 'server-state.json').write_text(json.dumps(dict(
            pid=self.process and self.process.pid, port=getattr(self, 'port', None))) + '\n')
