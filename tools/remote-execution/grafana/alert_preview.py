"""Shared Grafana /api/v1/eval client for the alert preview scripts."""
import copy
import json
import urllib.request


def evaluate(url, rule, expr, expected):
    """Evaluate `rule` with its first query's expression replaced by `expr`.

    Asserts the rule's condition yields `expected` for every output and
    returns the full response for the caller's reporting.
    """
    data = copy.deepcopy(rule["data"])
    data[0]["model"]["expr"] = expr
    request = urllib.request.Request(
        url + "/api/v1/eval",
        data=json.dumps({"data": data, "condition": rule["condition"]}).encode(),
        headers={"Content-Type": "application/json"},
    )
    response = json.load(urllib.request.urlopen(request, timeout=30))
    result = response["results"][rule["condition"]]
    assert result["status"] == 200 and not result.get("error"), response
    outputs = [v for frame in result["frames"] for column in frame["data"]["values"] for v in column]
    assert outputs and all(v == expected for v in outputs), response
    return response
