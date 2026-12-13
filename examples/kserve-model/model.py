"""A tiny KServe v2 model for the examples. Not for production.

The model, "fraud-detector", needs no GPU and no model file: it turns the mean of its input tensor
into a score between 0 and 1. It is served over the Open Inference Protocol (v2) by the KServe
Python SDK, which also provides the health and readiness endpoints
(`/v2/health/live`, `/v2/health/ready`, `/v2/models/fraud-detector/ready`).

So that token exchange can be checked end to end, every inference request reports some claims of
the bearer token it arrived with: they are logged, and returned in the reply's `parameters`
(`token_present`, `token_iss`, `token_aud`, `token_sub`, `token_client_id`, `token_act`). The raw
token is never logged or returned.

The token is decoded WITHOUT checking its signature, issuer, audience, or expiry. It is only
reported, never trusted. A real model server that relies on the caller's identity must verify
the token first.

So that failover can be tried, inference requests fail with 503 while the file named by the
environment variable KSERVE_MODEL_FAIL_FILE exists (not set by default). Health, readiness, and
metadata requests still succeed, as a server whose model is failing would answer them.
"""

import base64
import binascii
import json
import math
import os

import kserve
from kserve import InferOutput, InferRequest, InferResponse
from kserve.errors import ServerNotReady
from kserve.logging import logger

MODEL_NAME = "fraud-detector"

# While a file exists at this path, inference requests fail with 503.
FAIL_FILE = os.environ.get("KSERVE_MODEL_FAIL_FILE")

# The claims reported for each request: the standard ones that show who the token is for and which
# client asked for it (`client_id`, RFC 9068, and `act`, RFC 8693). Anything else in the token,
# such as the user's team or roles, is left out of the logs.
REPORTED_CLAIMS = ("iss", "aud", "sub", "client_id", "act")


def unverified_claims(authorization: str | None) -> dict | None:
    """Returns the payload of a bearer JWT without verifying it, or None if there is none.

    A header that is not a bearer token, or a token whose payload is not base64url-encoded JSON,
    gives None: this example only reports tokens, so a malformed one is reported as absent.
    """
    if not authorization:
        return None
    scheme, _, token = authorization.partition(" ")
    if scheme.lower() != "bearer" or token.count(".") != 2:
        return None
    payload = token.split(".")[1]
    try:
        decoded = base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4))
        claims = json.loads(decoded)
    except (binascii.Error, ValueError):
        return None
    return claims if isinstance(claims, dict) else None


def claim_text(value) -> str:
    """Writes a claim as text.

    An audience list becomes its entries separated by spaces, and an object (such as `act`) its
    JSON, compact and with sorted keys, so the same claim always gives the same text.
    """
    if isinstance(value, list):
        return " ".join(str(item) for item in value)
    if isinstance(value, dict):
        return json.dumps(value, separators=(",", ":"), sort_keys=True)
    return "" if value is None else str(value)


class FraudDetector(kserve.Model):
    def __init__(self, name: str):
        super().__init__(name)
        self.ready = False

    def load(self) -> bool:
        # Nothing to load: the "model" is a fixed formula.
        self.ready = True
        return self.ready

    async def predict(
        self,
        payload: InferRequest,
        headers: dict[str, str] | None = None,
        response_headers: dict[str, str] | None = None,
    ) -> InferResponse:
        claims = unverified_claims((headers or {}).get("authorization"))
        reported = {name: claim_text((claims or {}).get(name)) for name in REPORTED_CLAIMS}
        # %r quotes each value, so text a caller put in a token cannot forge extra log lines.
        logger.info(
            "inference request: token_present=%r iss=%r aud=%r sub=%r client_id=%r act=%r",
            claims is not None,
            reported["iss"],
            reported["aud"],
            reported["sub"],
            reported["client_id"],
            reported["act"],
        )
        if FAIL_FILE and os.path.exists(FAIL_FILE):
            # The KServe SDK answers this error with 503.
            raise ServerNotReady("failing on purpose: the fail file exists")

        # Take the mean in numpy, without copying the tensor into Python numbers.
        tensor = payload.inputs[0].as_numpy()
        mean = float(tensor.mean(dtype="float64")) if tensor.size else 0.0
        # The logistic function, written with tanh so a large input cannot overflow.
        score = 0.5 * (1.0 + math.tanh(mean / 2.0))
        output = InferOutput(name="fraud-score", shape=[1], datatype="FP32", data=[score])

        parameters = {"token_present": claims is not None}
        parameters.update({f"token_{name}": value for name, value in reported.items()})
        return InferResponse(
            response_id=payload.id or "",
            model_name=self.name,
            infer_outputs=[output],
            parameters=parameters,
        )


if __name__ == "__main__":
    model = FraudDetector(MODEL_NAME)
    model.load()
    # Command-line flags such as --http_port and --enable_grpc are read by the KServe SDK.
    kserve.ModelServer().start([model])
