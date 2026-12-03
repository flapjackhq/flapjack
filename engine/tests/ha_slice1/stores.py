"""Object-store transports. AWS resolution happens only in explicit --store s3 mode."""
import json
import hashlib
import os
from pathlib import Path
import re
import tempfile
import threading
from urllib.parse import parse_qs, unquote, urlsplit
from xml.etree import ElementTree as ET

from step1_probe import request


def safe_prefix(value):
    if not value or not all(re.fullmatch(r"[A-Za-z0-9_.-]+", p) and p not in (".", "..") for p in value.split("/")):
        raise ValueError("prefix needs safe nonempty components without leading/trailing slashes")
    return value


class CredentialFile:
    """Refresh the SDK chain into a private file understood by rust-s3's client.

    The SDK retains responsibility for role/SSO/web-identity/metadata refresh.
    Each engine S3 request reads credentials from this atomically replaced
    default profile while sharing its HA transport pool. Credentials never enter the artifact directory or output.
    """
    def __init__(self, credentials, interval=30):
        self.credentials = credentials
        self.tmp = tempfile.TemporaryDirectory(prefix="ha-credentials-")
        self.path = Path(self.tmp.name) / "credentials"
        self.stop = threading.Event()
        self.error = None
        try:
            self.refresh()
            self.thread = threading.Thread(target=self._loop, args=(interval,), daemon=True)
            self.thread.start()
        except BaseException:
            self.tmp.cleanup()
            raise

    def refresh(self):
        frozen = self.credentials.get_frozen_credentials()
        if self.stop.is_set():
            return
        # Reject newline injection into the INI profile; never log credential values.
        values = [frozen.access_key, frozen.secret_key, frozen.token or ""]
        if any("\n" in value or "\r" in value for value in values):
            raise ValueError("invalid credential format")
        payload = f"[default]\naws_access_key_id={values[0]}\naws_secret_access_key={values[1]}\n"
        if values[2]:
            payload += f"aws_session_token={values[2]}\n"
        temporary = self.path.with_suffix(".tmp")
        descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(descriptor, "w") as stream:
            stream.write(payload)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, self.path)

    def _loop(self, interval):
        while not self.stop.wait(interval):
            try:
                self.refresh()
                self.error = None
            except Exception as error:
                self.error = type(error).__name__

    def env(self):
        if self.error:
            raise RuntimeError("credential refresh failed: " + self.error)
        return {"AWS_ACCESS_KEY_ID": None, "AWS_SECRET_ACCESS_KEY": None, "AWS_SESSION_TOKEN": None,
                "AWS_SECURITY_TOKEN": None, "AWS_PROFILE": None, "AWS_DEFAULT_PROFILE": None,
                "AWS_SHARED_CREDENTIALS_FILE": str(self.path), "AWS_EC2_METADATA_DISABLED": "true"}

    def close(self):
        self.stop.set()
        self.thread.join(timeout=10)
        self.tmp.cleanup()
        if self.thread.is_alive():
            raise RuntimeError("credential refresh thread failed to stop")


class LocalStore:
    real_s3 = False
    region = "us-east-1"

    def __init__(self, endpoint, run_prefix):
        self.endpoint = endpoint.rstrip("/")
        self.run_prefix = safe_prefix(run_prefix)
        # SeaweedFS allocates a collection's volumes per bucket. A bucket per
        # test exhausts its volume slots before the full suite finishes. Match
        # real-S3 mode: one run bucket, with independent per-case prefixes.
        self.bucket = "ha-proof-" + hashlib.sha256(run_prefix.encode()).hexdigest()[:16]
        self._bucket_created = False
        self._bucket_lock = threading.Lock()

    def case(self, name):
        with self._bucket_lock:
            if not self._bucket_created:
                status, _, _ = self.request("/" + self.bucket, "PUT")
                if status != 200:
                    raise RuntimeError("local bucket creation failed")
                self._bucket_created = True
        return self.bucket, self.run_prefix + "/" + name

    def isolated_bucket_case(self, name):
        """Explicit local-only extra bucket for cross-bucket protocol proofs."""
        bucket = "ha-proof-" + hashlib.sha256((self.run_prefix+"/bucket/"+name).encode()).hexdigest()[:16]
        status, _, _ = self.request("/"+bucket,"PUT")
        if status != 200:
            raise RuntimeError("local alternate bucket creation failed")
        return bucket,self.run_prefix+"/"+name

    def request(self, path, method="GET", body=None, headers=None):
        return request(self.endpoint + path, method, body, headers)

    def env(self, proxy=None):
        return {"FLAPJACK_S3_ENDPOINT": proxy.base if proxy else self.endpoint,
                "AWS_ACCESS_KEY_ID": "local-test", "AWS_SECRET_ACCESS_KEY": "local-test",
                "AWS_SESSION_TOKEN": None, "AWS_SECURITY_TOKEN": None,
                "AWS_EC2_METADATA_DISABLED": "true", "AWS_SHARED_CREDENTIALS_FILE": None}

    def label(self, profile):
        return f"LOCAL STORE; loopback Docker SeaweedFS; {profile} build"

    def close(self):
        pass


class S3Store:
    real_s3 = True
    endpoint = None

    def __init__(self, run_id):
        # Botocore's unmodified provider chain supports environment/session
        # credentials, profiles, assume-role, SSO, web identity, ECS and EC2 roles.
        import botocore.session
        from botocore.config import Config
        self.bucket = os.environ["HA_TEST_S3_BUCKET"]
        self.region = os.environ["HA_TEST_S3_REGION"]
        self.run_prefix = safe_prefix(os.environ["HA_TEST_S3_PREFIX"]) + "/" + run_id
        session = botocore.session.get_session()
        credentials = session.get_credentials()
        if credentials is None:
            raise RuntimeError("standard AWS credential chain returned no credentials")
        self.client = session.create_client("s3", region_name=self.region,
            config=Config(retries={"max_attempts": 0}, connect_timeout=5, read_timeout=3600, ignore_configured_endpoint_urls=True))
        try:
            self.credential_file = CredentialFile(credentials)
        except BaseException:
            self.client.close()
            raise

    def case(self, name):
        # Use the supplied bucket. Never create/delete a bucket or erase objects.
        return self.bucket, self.run_prefix + "/" + name

    def request(self, path, method="GET", body=None, headers=None):
        from botocore.exceptions import ClientError
        url = urlsplit(path)
        parsed = unquote(url.path).lstrip("/").split("/", 1)
        if not parsed or parsed[0] != self.bucket:
            raise ValueError("S3 request escapes the harness run prefix")
        hdr = {k.lower(): v for k, v in (headers or {}).items()}
        try:
            if method == "GET" and len(parsed) == 2 and not parsed[1]:
                return self._list_xml(parse_qs(url.query))
            if len(parsed) != 2 or not parsed[1].startswith(self.run_prefix + "/"):
                raise ValueError("S3 request escapes the harness run prefix")
            if url.query:
                # File PUTs are presigned by the engine. The SDK signs again for
                # the backend, just as it replaces incoming Authorization headers.
                # Discard only authentication parameters: silently dropping an
                # operation query (uploadId, partNumber, acl, etc.) is unsafe.
                auth_fields = {"X-Amz-Algorithm", "X-Amz-Credential", "X-Amz-Date", "X-Amz-Expires",
                               "X-Amz-SignedHeaders", "X-Amz-Signature", "X-Amz-Security-Token"}
                query = parse_qs(url.query, keep_blank_values=True)
                operation = {key: values for key, values in query.items() if key not in auth_fields}
                if operation:
                    return self._multipart(parsed[1], method, operation, body, hdr)
                if (method != "PUT" or set(query) - auth_fields
                        or any(len(values) != 1 or not values[0] for values in query.values())
                        or query.get("X-Amz-Algorithm", ["AWS4-HMAC-SHA256"]) != ["AWS4-HMAC-SHA256"]):
                    raise ValueError("unsupported object query parameters")
            args = {"Bucket": self.bucket, "Key": parsed[1]}
            if method == "PUT":
                args["Body"] = body or b""
                for header, argument in [("if-none-match", "IfNoneMatch"), ("content-type", "ContentType"),
                                         ("x-amz-server-side-encryption", "ServerSideEncryption"),
                                         ("x-amz-server-side-encryption-aws-kms-key-id", "SSEKMSKeyId")]:
                    if header in hdr:
                        args[argument] = hdr[header]
                result = self.client.put_object(**args)
                return result["ResponseMetadata"]["HTTPStatusCode"], b"", {}
            if method == "GET":
                result = self.client.get_object(**args)
                try:
                    data = result["Body"].read()
                finally:
                    result["Body"].close()
                return result["ResponseMetadata"]["HTTPStatusCode"], data, {}
            raise ValueError("unsupported object-store test method")
        except ClientError as error:
            return error.response["ResponseMetadata"]["HTTPStatusCode"], json.dumps({"Code": error.response["Error"]["Code"]}).encode(), {}

    def _multipart(self, key, method, query, body, headers):
        if any(len(values) != 1 for values in query.values()):
            raise ValueError("ambiguous multipart parameters")
        args = {"Bucket": self.bucket, "Key": key}
        values = {name: items[0] for name, items in query.items()}
        if method == "POST" and values == {"uploads": ""}:
            for header, argument in [("content-type", "ContentType"),
                                     ("x-amz-server-side-encryption", "ServerSideEncryption"),
                                     ("x-amz-server-side-encryption-aws-kms-key-id", "SSEKMSKeyId")]:
                if header in headers:
                    args[argument] = headers[header]
            result = self.client.create_multipart_upload(**args)
            root = ET.Element("InitiateMultipartUploadResult")
            for name, value in [("Bucket", self.bucket), ("Key", key), ("UploadId", result["UploadId"])]:
                ET.SubElement(root, name).text = value
        elif method == "PUT" and set(values) == {"uploadId", "partNumber"} and values["uploadId"] and values["partNumber"].isdigit():
            result = self.client.upload_part(**args, UploadId=values["uploadId"], PartNumber=int(values["partNumber"]), Body=body or b"")
            return result["ResponseMetadata"]["HTTPStatusCode"], b"", {"ETag": result["ETag"]}
        elif method == "POST" and set(values) == {"uploadId"} and values["uploadId"]:
            if headers.get("if-none-match") != "*":
                raise ValueError("multipart completion must be create-if-absent")
            document = ET.fromstring(body)
            parts = [{"PartNumber": int(part.findtext("{*}PartNumber")), "ETag": part.findtext("{*}ETag")} for part in document.findall("{*}Part")]
            result = self.client.complete_multipart_upload(**args, UploadId=values["uploadId"], MultipartUpload={"Parts": parts}, IfNoneMatch="*")
            root = ET.Element("CompleteMultipartUploadResult")
            for name, value in [("Bucket", self.bucket), ("Key", key), ("ETag", result["ETag"])]:
                ET.SubElement(root, name).text = value
        elif method == "DELETE" and set(values) == {"uploadId"} and values["uploadId"]:
            result = self.client.abort_multipart_upload(**args, UploadId=values["uploadId"])
            return result["ResponseMetadata"]["HTTPStatusCode"], b"", {}
        else:
            raise ValueError("unsupported multipart parameters")
        return result["ResponseMetadata"]["HTTPStatusCode"], ET.tostring(root), {"Content-Type": "application/xml"}

    def _list_xml(self, query):
        # rust-s3 uses S3's XML wire protocol. The SDK returns a dict, so the
        # forwarding proxy translates only this read/list response back to XML.
        if query.get("list-type") != ["2"] or len(query.get("prefix", [])) != 1:
            raise ValueError("only prefix-scoped ListObjectsV2 is supported")
        prefix = query["prefix"][0]
        if not prefix.startswith(self.run_prefix + "/"):
            raise ValueError("LIST escapes the harness run prefix")
        args = {"Bucket": self.bucket, "Prefix": prefix}
        for key, argument in [("continuation-token", "ContinuationToken"), ("delimiter", "Delimiter")]:
            if key in query:
                if len(query[key]) != 1:
                    raise ValueError("ambiguous LIST parameter")
                args[argument] = query[key][0]
        if "max-keys" in query:
            if len(query["max-keys"]) != 1 or not query["max-keys"][0].isdigit():
                raise ValueError("invalid LIST max-keys")
            args["MaxKeys"] = int(query["max-keys"][0])
        if "start-after" in query:
            if len(query["start-after"]) != 1:
                raise ValueError("ambiguous LIST start-after")
            args["StartAfter"] = query["start-after"][0]
        if set(query) - {"list-type", "prefix", "continuation-token", "delimiter", "max-keys", "start-after"}:
            raise ValueError("unsupported LIST parameter")
        result = self.client.list_objects_v2(**args)
        root = ET.Element("ListBucketResult", xmlns="http://s3.amazonaws.com/doc/2006-03-01/")
        for tag, value in [("Name", self.bucket), ("Prefix", prefix), ("MaxKeys", result.get("MaxKeys", 1000)),
                           ("IsTruncated", str(result.get("IsTruncated", False)).lower())]:
            ET.SubElement(root, tag).text = str(value)
        if result.get("NextContinuationToken"):
            ET.SubElement(root, "NextContinuationToken").text = result["NextContinuationToken"]
        for item in result.get("Contents", []):
            content = ET.SubElement(root, "Contents")
            for tag in ("Key", "LastModified", "ETag", "Size", "StorageClass"):
                if tag in item:
                    value = item[tag].isoformat() if tag == "LastModified" else str(item[tag])
                    ET.SubElement(content, tag).text = value
        for item in result.get("CommonPrefixes", []):
            ET.SubElement(ET.SubElement(root, "CommonPrefixes"), "Prefix").text = item["Prefix"]
        return result.get("ResponseMetadata", {}).get("HTTPStatusCode", 200), ET.tostring(root), {"Content-Type": "application/xml"}

    def env(self, proxy=None):
        if proxy:
            # This proxy holds no object data. It signs/forwards through the SDK
            # to the real bucket and can drop/delay only the transport replies.
            return LocalStore.env(self, proxy)
        return {**self.credential_file.env(), "FLAPJACK_S3_ENDPOINT": None}

    def label(self, profile):
        return f"REAL S3; region={self.region}; {profile} build; fault cases include a loopback forwarding proxy"

    def close(self):
        try:
            self.credential_file.close()
        finally:
            self.client.close()
