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
            # The physical ID holds the zones chosen before (a failed create's is the stack's
            # ARN). Subnets already run in them, so an update keeps them and adds zones after.
            chosen = []
            if event["RequestType"] == "Update" and ":" not in physical_id:
                chosen = physical_id.split(",")
            usable = usable_zones(properties, count)
            chosen += [zone for zone in usable if zone not in chosen][:max(count - len(chosen), 0)]
            physical_id = ",".join(chosen[:count])
            data = {"ZoneNames": physical_id}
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


def usable_zones(properties, count):
    """The region's zones, in name order, that offer every machine type; at least `count`."""
    machines = sorted({machine for machine in properties.get("InstanceTypes", []) if machine})
    # One attempt per call: the calls and the response must finish within the function's 60
    # seconds, or CloudFormation waits an hour for an answer.
    ec2 = boto3.client("ec2", config=Config(
        connect_timeout=5, read_timeout=10,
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
    if len(usable) < count:
        raise ValueError(
            f"AvailabilityZones is {count}, but only {len(usable)} zones offer every selected "
            f"machine type: [{', '.join(usable)}]. "
            + "".join(
                f"{machine} is offered in [{', '.join(z for z in zones if z in offered[machine])}]. "
                for machine in machines
            )
            + "Lower AvailabilityZones, or choose a machine type offered in more zones."
        )
    return usable
