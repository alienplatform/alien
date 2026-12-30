"""Setup-only CloudFormation lookup for zones that offer every selected machine type."""
import json
import urllib.request

import boto3
from botocore.config import Config


def handler(event, context):
    physical_id = event.get("PhysicalResourceId") or (
        event["StackId"] + ":" + event["LogicalResourceId"]
    )
    status, reason, data = "SUCCESS", "Availability Zones selected", {}
    try:
        if event["RequestType"] != "Delete":
            properties = event["ResourceProperties"]
            count = int(properties["RequestedCount"])
            if count < 1 or count > 3:
                raise ValueError("AvailabilityZones must be 1, 2 or 3")
            # The physical ID lists every zone chosen so far, in order; zone names have no colon,
            # and after a failed create it is "<stack ARN>:<logical ID>". Subnets run in the first
            # `count` of them, so an update keeps those and reads AWS only to choose zones it has
            # never had. Lowering the count keeps the ID, so rolling either change back reads
            # nothing and cannot fail. The cost: raising the count back reuses a zone it had
            # without checking that zone offers machines chosen since.
            chosen = []
            if event["RequestType"] == "Update" and ":" not in physical_id:
                chosen = physical_id.split(",")
            if count > len(chosen):
                chosen += new_zones(properties, chosen, count)
            physical_id = ",".join(chosen)
            data = {"ZoneNames": ",".join(chosen[:count])}
    except Exception as error:
        status, reason = "FAILED", str(error)[:1000]
    finally:
        body = json.dumps({
            "Status": status, "Reason": reason, "PhysicalResourceId": physical_id,
            "StackId": event["StackId"], "RequestId": event["RequestId"],
            "LogicalResourceId": event["LogicalResourceId"], "NoEcho": False, "Data": data,
        }).encode("utf-8")
        request = urllib.request.Request(
            event["ResponseURL"], data=body, method="PUT",
            headers={"Content-Type": "", "Content-Length": str(len(body))},
        )
        # Response transport failures must propagate, otherwise CloudFormation waits for timeout.
        with urllib.request.urlopen(request, timeout=20):
            pass


def new_zones(properties, chosen, count):
    """Zones not yet chosen that offer every machine type, in name order, enough for `count`."""
    machines = sorted({machine for machine in properties.get("InstanceTypes", []) if machine})
    # One attempt per call (3s connect, 7s read): two calls (a few machine types fit one offerings
    # page) and the 20s response fit the function's 60s timeout, or CloudFormation waits an hour.
    ec2 = boto3.client("ec2", config=Config(
        connect_timeout=3, read_timeout=7,
        retries={"mode": "standard", "total_max_attempts": 1},
    ))
    zones = sorted(
        zone["ZoneName"]
        for zone in ec2.describe_availability_zones(
            Filters=[
                {"Name": "state", "Values": ["available"]},
                {"Name": "zone-type", "Values": ["availability-zone"]},
            ],
            AllAvailabilityZones=False,
        )["AvailabilityZones"]
    )
    offered = {machine: set() for machine in machines}
    if machines:
        pages = ec2.get_paginator("describe_instance_type_offerings").paginate(
            LocationType="availability-zone",
            Filters=[{"Name": "instance-type", "Values": machines}],
        )
        for page in pages:
            for offering in page["InstanceTypeOfferings"]:
                offered[offering["InstanceType"]].add(offering["Location"])
    usable = [zone for zone in zones if all(zone in offered[machine] for machine in machines)]
    added = [zone for zone in usable if zone not in chosen][:count - len(chosen)]
    if len(chosen) + len(added) < count:
        raise ValueError(
            f"AvailabilityZones is {count}, but only {len(usable)} zones offer every selected "
            f"machine type: [{', '.join(usable)}]. "
            + "".join(
                f"{machine} is offered in [{', '.join(z for z in zones if z in offered[machine])}]. "
                for machine in machines
            )
            + "Lower AvailabilityZones, or choose a machine type offered in more zones."
        )
    return added
