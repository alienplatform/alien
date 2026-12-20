"""Exercise the embedded handler's AWS and CloudFormation response contract."""
import importlib.util
import json
import sys
import unittest
from unittest.mock import MagicMock, patch

sys.dont_write_bytecode = True
boto3 = MagicMock()
sys.modules["boto3"] = boto3
sys.modules["botocore"] = MagicMock()
sys.modules["botocore.config"] = MagicMock()
spec = importlib.util.spec_from_file_location("lookup", sys.argv.pop(1))
lookup = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lookup)

# eu-north-1 on 2026-12-15: m8id.2xlarge is not offered in zone b.
ZONES = ["eu-north-1b", "eu-north-1c", "eu-north-1a"]
OFFERINGS = {
    "m8id.2xlarge": ["eu-north-1a", "eu-north-1c"],
    "c8id.2xlarge": ["eu-north-1a", "eu-north-1b", "eu-north-1c"],
}


class LookupTests(unittest.TestCase):
    def setUp(self):
        boto3.reset_mock()
        lookup.Config.reset_mock()
        ec2 = boto3.client.return_value
        ec2.describe_availability_zones.return_value = {
            "AvailabilityZones": [{"ZoneName": zone} for zone in ZONES]
        }

        def pages(LocationType, Filters):
            self.assertEqual(LocationType, "availability-zone")
            [instance_types] = [f["Values"] for f in Filters if f["Name"] == "instance-type"]
            offerings = [
                {"InstanceType": machine, "Location": zone}
                for machine in instance_types
                for zone in OFFERINGS.get(machine, [])
            ]
            # Two pages, so a handler that reads only the first misses zones.
            return [{"InstanceTypeOfferings": offerings[:1]}, {"InstanceTypeOfferings": offerings[1:]}]

        ec2.get_paginator.return_value.paginate.side_effect = pages
        self.event = {
            "RequestType": "Create", "StackId": "stack", "LogicalResourceId": "Lookup",
            "RequestId": "request", "ResponseURL": "https://response.example.test",
            "ResourceProperties": {"RequestedCount": "2", "InstanceTypes": ["m8id.2xlarge", ""]},
        }

    def invoke(self):
        with patch.object(lookup.urllib.request, "urlopen") as http:
            lookup.handler(self.event, None)
            request = http.call_args.args[0]
            self.assertEqual(request.get_method(), "PUT")
            self.assertEqual(request.full_url, self.event["ResponseURL"])
            self.assertEqual(int(request.get_header("Content-length")), len(request.data))
            return json.loads(request.data)

    def test_create_skips_zones_that_lack_a_machine(self):
        response = self.invoke()
        self.assertEqual(response["Status"], "SUCCESS", response["Reason"])
        self.assertEqual(response["Data"], {"ZoneNames": "eu-north-1a,eu-north-1c"})
        self.assertEqual(response["PhysicalResourceId"], "eu-north-1a,eu-north-1c")
        lookup.Config.assert_called_once_with(connect_timeout=3, read_timeout=7,
                                             retries={"mode": "standard", "total_max_attempts": 1})
        boto3.client.return_value.describe_availability_zones.assert_called_once_with(
            Filters=[{"Name": "state", "Values": ["available"]},
                     {"Name": "zone-type", "Values": ["availability-zone"]}],
            AllAvailabilityZones=False,
        )

    def test_every_machine_must_be_offered(self):
        self.event["ResourceProperties"]["InstanceTypes"] = ["c8id.2xlarge", "m8id.2xlarge"]
        self.event["ResourceProperties"]["RequestedCount"] = "1"
        response = self.invoke()
        self.assertEqual(response["Data"], {"ZoneNames": "eu-north-1a"})
        # The ID records only zones that get subnets, so raising the count later checks the rest.
        self.assertEqual(response["PhysicalResourceId"], "eu-north-1a")

    def test_machines_chosen_at_registration_take_the_region_zones(self):
        self.event["ResourceProperties"]["InstanceTypes"] = [""]
        self.event["ResourceProperties"]["RequestedCount"] = "3"
        self.assertEqual(self.invoke()["Data"],
                         {"ZoneNames": "eu-north-1a,eu-north-1b,eu-north-1c"})
        boto3.client.return_value.get_paginator.assert_not_called()

    def test_too_few_zones_fail_naming_the_machine_and_its_zones(self):
        self.event["ResourceProperties"]["RequestedCount"] = "3"
        response = self.invoke()
        self.assertEqual(response["Status"], "FAILED")
        self.assertEqual(
            response["Reason"],
            "AvailabilityZones is 3, but only 2 zones offer every selected machine type: "
            "[eu-north-1a, eu-north-1c]. m8id.2xlarge is offered in [eu-north-1a, eu-north-1c]. "
            "Lower AvailabilityZones, or choose a machine type offered in more zones.",
        )
        self.assertEqual(response["PhysicalResourceId"], "stack:Lookup")

    def test_update_that_keeps_or_lowers_the_count_never_reads_aws(self):
        # A rollback sends these updates too, so an AWS error must not fail them. Zone b no longer
        # offering the machine does not move its subnets.
        boto3.client.return_value.describe_availability_zones.side_effect = RuntimeError("Throttling")
        try:
            for previous, count, zones in [
                ("eu-north-1b,eu-north-1c", "2", "eu-north-1b,eu-north-1c"),
                ("eu-north-1a,eu-north-1c,eu-north-1b", "1", "eu-north-1a"),
                # Rolling back a lowered count: the ID still lists the third zone.
                ("eu-north-1a,eu-north-1c,eu-north-1b", "3", "eu-north-1a,eu-north-1c,eu-north-1b"),
            ]:
                with self.subTest(previous=previous, count=count):
                    self.event.update(RequestType="Update", PhysicalResourceId=previous)
                    self.event["ResourceProperties"]["RequestedCount"] = count
                    response = self.invoke()
                    self.assertEqual(response["Status"], "SUCCESS", response["Reason"])
                    self.assertEqual(response["PhysicalResourceId"], previous)
                    self.assertEqual(response["Data"], {"ZoneNames": zones})
        finally:
            boto3.client.return_value.describe_availability_zones.side_effect = None
        boto3.client.assert_not_called()

    def test_growing_adds_a_zone_that_offers_the_machine_after_the_kept_ones(self):
        self.event.update(RequestType="Update", PhysicalResourceId="eu-north-1b,eu-north-1c")
        self.event["ResourceProperties"]["RequestedCount"] = "3"
        response = self.invoke()
        self.assertEqual(response["Status"], "SUCCESS", response["Reason"])
        self.assertEqual(response["PhysicalResourceId"], "eu-north-1b,eu-north-1c,eu-north-1a")
        self.assertEqual(response["Data"], {"ZoneNames": "eu-north-1b,eu-north-1c,eu-north-1a"})

    def test_raising_the_count_back_reuses_a_zone_it_had_without_reading_aws(self):
        # Lowered from 2 to 1, then the machine changed to one zone b lacks: the rollback of a
        # lowered count sends this same event, so it must not read AWS or fail.
        self.event.update(RequestType="Update", PhysicalResourceId="eu-north-1a,eu-north-1b")
        self.event["ResourceProperties"]["InstanceTypes"] = ["m8id.2xlarge"]
        response = self.invoke()
        self.assertEqual(response["Data"], {"ZoneNames": "eu-north-1a,eu-north-1b"})
        boto3.client.assert_not_called()

    def test_update_after_a_failed_create_chooses_zones_again(self):
        self.event.update(RequestType="Update", PhysicalResourceId="stack:Lookup")
        self.assertEqual(self.invoke()["Data"], {"ZoneNames": "eu-north-1a,eu-north-1c"})

    def test_update_adds_a_zone_after_the_chosen_ones(self):
        self.event.update(RequestType="Update", PhysicalResourceId="eu-north-1c,eu-north-1b")
        self.event["ResourceProperties"].update(RequestedCount="3", InstanceTypes=["c8id.2xlarge"])
        self.assertEqual(self.invoke()["Data"],
                         {"ZoneNames": "eu-north-1c,eu-north-1b,eu-north-1a"})

    def test_update_that_cannot_add_a_zone_fails_and_keeps_the_resource(self):
        self.event.update(RequestType="Update", PhysicalResourceId="eu-north-1a,eu-north-1c")
        self.event["ResourceProperties"]["RequestedCount"] = "3"
        response = self.invoke()
        self.assertEqual(response["Status"], "FAILED")
        self.assertIn("m8id.2xlarge is offered in [eu-north-1a, eu-north-1c]", response["Reason"])
        self.assertEqual(response["PhysicalResourceId"], "eu-north-1a,eu-north-1c")

    def test_delete_never_queries_aws(self):
        self.event.update(RequestType="Delete", PhysicalResourceId="eu-north-1a,eu-north-1c")
        self.event.pop("ResourceProperties")
        response = self.invoke()
        self.assertEqual(response["Status"], "SUCCESS")
        self.assertEqual(response["Data"], {})
        boto3.client.assert_not_called()

    def test_aws_failure_still_responds(self):
        boto3.client.return_value.describe_availability_zones.side_effect = RuntimeError("access denied")
        try:
            response = self.invoke()
        finally:
            boto3.client.return_value.describe_availability_zones.side_effect = None
        self.assertEqual(response["Status"], "FAILED")
        self.assertIn("access denied", response["Reason"])

    def test_response_failure_is_not_swallowed(self):
        with patch.object(lookup.urllib.request, "urlopen", side_effect=TimeoutError("response timeout")):
            with self.assertRaises(TimeoutError):
                lookup.handler(self.event, None)


unittest.main()
