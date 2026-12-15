"""Provider-state boundary cases for scoped retention preparation."""
import contextlib
import copy
import importlib.util
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('retention', 'retain-data.py')
retention = importlib.util.module_from_spec(spec)
spec.loader.exec_module(retention)


class AzureRetention(unittest.TestCase):
    def setUp(self):
        self.rule = {'enabled': True, 'filters': [{'prefix_match': ['data/']}],
                     'actions': [{'base_blob': [{'delete_after_days_since_modification_greater_than': 0}]}]}
        self.state = {'resources': [
            {'mode': 'managed', 'type': 'azurerm_storage_account', 'name': 'shared',
             'instances': [{'attributes': {'id': 'account'}}]},
            {'mode': 'managed', 'type': 'azurerm_storage_container', 'name': 'data',
             'instances': [{'attributes': {'id': 'container', 'name': 'data', 'storage_account_id': 'account'}}]},
            {'mode': 'managed', 'type': 'azurerm_storage_management_policy', 'name': 'shared',
             'instances': [{'attributes': {'storage_account_id': 'account', 'rule': [self.rule]}}]},
        ]}
        self.selected = {'azurerm_storage_container.data'}

    def test_noop_and_postgres_only_removal_preserve_active_storage_policy(self):
        retention.azure_expiry_guard(self.state, set())
        retention.azure_expiry_guard(self.state, {'azurerm_postgresql_flexible_server.database'})

    def test_data_source_with_same_name_is_not_detached(self):
        foreign = copy.deepcopy(self.state['resources'][1])
        foreign['mode'] = 'data'
        foreign['instances'][0]['attributes'] = {'id': 'foreign'}
        self.state['resources'].append(foreign)
        self.rule['enabled'] = False
        retention.azure_expiry_guard(self.state, self.selected)

    def test_container_removal_blocks_applicable_zero_day_expiry(self):
        with self.assertRaisesRegex(RuntimeError, 'Disable Azure storage lifecycle'):
            retention.azure_expiry_guard(self.state, self.selected)

    def test_name_based_container_state_preserves_expiry_guard(self):
        account = '/subscriptions/sub/resourceGroups/group/providers/Microsoft.Storage/storageAccounts/shared'
        attributes = self.state['resources'][1]['instances'][0]['attributes']
        attributes.update(storage_account_id=None, storage_account_name='shared',
                          resource_manager_id=account + '/blobServices/default/containers/data')
        self.state['resources'][2]['instances'][0]['attributes']['storage_account_id'] = account
        with self.assertRaisesRegex(RuntimeError, 'Disable Azure storage lifecycle'):
            retention.azure_expiry_guard(self.state, self.selected)
        self.rule['enabled'] = False
        retention.azure_expiry_guard(self.state, self.selected)

        for invalid in [None, 'https://shared.blob.core.windows.net/data',
                        account + '/blobServices/default/containers/other',
                        account.replace('/shared', '/other') + '/blobServices/default/containers/data']:
            with self.subTest(resource_manager_id=invalid):
                attributes['resource_manager_id'] = invalid
                with self.assertRaisesRegex(RuntimeError, 'Cannot identify retained Azure container'):
                    retention.azure_expiry_guard(self.state, self.selected)

    def test_unrelated_prefix_and_disabled_delete_do_not_block(self):
        for prefix in ['sibling/', 'database/']:
            self.rule['filters'][0]['prefix_match'] = [prefix]
            retention.azure_expiry_guard(self.state, self.selected)
        self.rule['filters'] = []
        self.rule['enabled'] = False
        retention.azure_expiry_guard(self.state, self.selected)

    def test_whole_account_detach_includes_all_containers(self):
        self.rule['filters'][0]['prefix_match'] = ['sibling/']
        with self.assertRaisesRegex(RuntimeError, 'Disable Azure storage lifecycle'):
            retention.azure_expiry_guard(self.state, {'azurerm_storage_account.shared'})

    def test_tiering_and_unset_delete_ages_are_preserved(self):
        self.rule['actions'] = [{'base_blob': [{
            'tier_to_cool_after_days_since_modification_greater_than': 1,
            'delete_after_days_since_modification_greater_than': -1,
            'delete_after_days_since_creation_greater_than': None}]}]
        retention.azure_expiry_guard(self.state, self.selected)

    def test_snapshot_version_broad_prefix_and_unknown_actions_fail_closed(self):
        for kind in ['snapshot', 'version']:
            for prefix in ['', 'da', 'data/', 'data/nested/']:
                rule = copy.deepcopy(self.rule)
                rule['filters'][0]['prefix_match'] = [prefix]
                rule['actions'] = [{kind: [{'delete_after_days_since_creation_greater_than': 2}]}]
                self.state['resources'][2]['instances'][0]['attributes']['rule'] = [rule]
                with self.assertRaisesRegex(RuntimeError, 'Disable Azure storage lifecycle'):
                    retention.azure_expiry_guard(self.state, self.selected)
        rule['actions'] = [{'future_action': [{}]}]
        with self.assertRaisesRegex(RuntimeError, 'Unknown applicable'):
            retention.azure_expiry_guard(self.state, self.selected)


class DynamoRetention(unittest.TestCase):
    def setUp(self):
        self.arn = 'arn:aws:dynamodb:us-east-2:123456789012:table/owned-data'
        self.state = {'resources': [{'mode': 'managed', 'type': 'aws_dynamodb_table',
            'name': 'data', 'instances': [{'attributes': {'id': 'owned-data', 'arn': self.arn}}]}]}
        self.selected = [{'address': 'aws_dynamodb_table.data', 'id': 'owned-data'}]

    def invoke(self, observations):
        calls = []
        def aws(arguments, **kwargs):
            calls.append(arguments)
            self.assertEqual(arguments[arguments.index('--table-name') + 1], self.arn)
            observed = observations.pop(0)
            if isinstance(observed, str):
                return retention.subprocess.CompletedProcess(arguments, 254, '', observed)
            return retention.subprocess.CompletedProcess(arguments, 0, retention.json.dumps(observed), '')
        with patch.object(retention.subprocess, 'run', side_effect=aws):
            retention.protect_dynamodb_ttl(self.state, self.selected)
        return calls

    def test_disable_uses_observed_custom_attribute_and_confirms_before_detach(self):
        calls = self.invoke([{'Table': {'TableArn': self.arn}},
            {'TimeToLiveDescription': {'TimeToLiveStatus': 'ENABLED', 'AttributeName': 'custom_expiry'}},
            {}, {'TimeToLiveDescription': {'TimeToLiveStatus': 'DISABLED'}}])
        self.assertEqual([call[2] for call in calls],
            ['describe-table', 'describe-time-to-live', 'update-time-to-live', 'describe-time-to-live'])
        request = retention.json.loads(calls[2][calls[2].index('--time-to-live-specification') + 1])
        self.assertEqual(request, {'Enabled': False, 'AttributeName': 'custom_expiry'})

    def test_transition_unknown_identity_and_denied_reads_never_authorize_detach(self):
        for status in ['ENABLING', 'DISABLING', 'UNKNOWN', None]:
            with self.assertRaisesRegex(RuntimeError, 'not confirmed DISABLED'):
                self.invoke([{'Table': {'TableArn': self.arn}},
                    {'TimeToLiveDescription': {'TimeToLiveStatus': status}}])
        with self.assertRaisesRegex(RuntimeError, 'identity changed'):
            self.invoke([{'Table': {'TableArn': self.arn.replace('123456789012', '999999999999')}}])
        with patch.object(retention.subprocess, 'run', side_effect=FileNotFoundError('aws')):
            with self.assertRaisesRegex(RuntimeError, 'requires AWS CLI with the installer credentials; nothing detached'):
                retention.protect_dynamodb_ttl(self.state, self.selected)
        enabled = [{'Table': {'TableArn': self.arn}},
            {'TimeToLiveDescription': {'TimeToLiveStatus': 'ENABLED', 'AttributeName': 'expiry'}}]
        denied = ('An error occurred (AccessDeniedException) when calling the UpdateTimeToLive '
            'operation: not authorized to perform: dynamodb:UpdateTimeToLive')
        with self.assertRaises(RuntimeError) as raised:
            self.invoke(enabled + [denied])
        self.assertEqual(str(raised.exception), f'DynamoDB update-time-to-live failed: {denied}. '
            'Retention needs the installer credentials with DescribeTable, DescribeTimeToLive '
            'and UpdateTimeToLive permissions; nothing detached')

    def test_ttl_change_window_is_reported_as_a_wait_not_a_permission_failure(self):
        # The CLI's error, verbatim, for disabling TTL on a table created with TTL minutes ago.
        window = ('\nAn error occurred (ValidationException) when calling the UpdateTimeToLive '
            'operation: Time to live has been modified multiple times within a fixed interval\n')
        with self.assertRaises(RuntimeError) as raised:
            self.invoke([{'Table': {'TableArn': self.arn}},
                {'TimeToLiveDescription': {'TimeToLiveStatus': 'ENABLED', 'AttributeName': 'expiry'}},
                window])
        self.assertEqual(str(raised.exception), 'DynamoDB is still processing an earlier TTL '
            'change on this table, which takes up to an hour. Wait and rerun this retention '
            'command; nothing detached')

    def test_noop_and_declaration_removal_touch_only_selected_tables(self):
        with patch.object(retention.subprocess, 'run') as aws:
            retention.protect_dynamodb_ttl(self.state, [])
            aws.assert_not_called()
        calls = self.invoke([{'Table': {'TableArn': self.arn}},
            {'TimeToLiveDescription': {'TimeToLiveStatus': 'DISABLED'}}])
        self.assertEqual(len(calls), 2)


class NeverStartedInstall(unittest.TestCase):
    """An install that failed before it ever ran: detach, destroy the rest, delete the empty buckets."""

    def setUp(self):
        self.state = {'version': 4, 'lineage': 'lineage', 'serial': 7, 'resources': [
            {'mode': 'managed', 'type': 'aws_s3_bucket', 'name': 'data', 'module': 'module.deployment',
             'instances': [{'attributes': {'id': 'acme-data', 'bucket': 'acme-data', 'region': 'eu-north-1'}}]},
            {'mode': 'managed', 'type': 'aws_s3_bucket', 'name': 'logs', 'module': 'module.deployment',
             'instances': [{'index_key': 0, 'attributes': {'id': 'acme-logs', 'bucket': 'acme-logs', 'region': 'eu-north-1'}}]},
            {'mode': 'managed', 'type': 'aws_s3_bucket', 'name': 'other', 'module': 'module.deployment',
             'instances': [{'attributes': {'id': 'not-retained', 'bucket': 'not-retained'}}]},
            {'mode': 'managed', 'type': 'aws_kms_key', 'name': 'data', 'module': 'module.deployment',
             'instances': [{'attributes': {'id': 'key-id'}}]},
            {'mode': 'managed', 'type': 'terraform_data', 'name': 'retention_inventory', 'module': 'module.deployment',
             'instances': [{'attributes': {'id': 'inventory', 'input': {'value': {
                 'version': 1, 'addresses': ['aws_s3_bucket.data', 'aws_s3_bucket.logs', 'aws_kms_key.data']}}}}]},
        ]}

    def test_prints_one_delete_command_per_detached_bucket_and_never_forces(self):
        selected = [{'address': 'module.deployment.aws_s3_bucket.data', 'id': 'acme-data'},
                    {'address': 'module.deployment.aws_s3_bucket.logs[0]', 'id': 'acme-logs'},
                    {'address': 'module.deployment.aws_kms_key.data', 'id': 'key-id'}]
        self.assertEqual(retention.bucket_deletions(self.state, selected), [
            'aws s3api delete-bucket --bucket acme-data --region eu-north-1',
            'aws s3api delete-bucket --bucket acme-logs --region eu-north-1'])
        self.assertEqual(retention.bucket_deletions(self.state, []), [])

    def test_detach_output_ends_with_the_bucket_deletions(self):
        manifest = ['aws_s3_bucket.data', 'aws_s3_bucket.logs', 'aws_kms_key.data']
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'retained-data.json').write_text(json.dumps(manifest))
            removed = []
            def run(arguments, **kwargs):
                self.assertEqual(arguments[:4], ['terraform', 'state', 'rm', '-lock-timeout=60s'])
                removed.extend(arguments[4:])
                return subprocess.CompletedProcess(arguments, 0, '', '')
            output = io.StringIO()
            with patch.object(retention, '__file__', str(root / 'retain-data.py')), \
                    patch.object(retention, 'CLI', 'terraform', create=True), \
                    patch.object(retention, 'tf', return_value=json.dumps(self.state)), \
                    patch.object(retention.subprocess, 'run', side_effect=run), \
                    patch.object(sys, 'argv', ['retain-data.py', '--module-address', 'module.deployment',
                                               '--receipt-dir', str(root / 'receipts'), '--detach']), \
                    contextlib.redirect_stdout(output):
                retention.main()
        self.assertEqual(removed, ['module.deployment.aws_s3_bucket.data',
                                   'module.deployment.aws_s3_bucket.logs[0]',
                                   'module.deployment.aws_kms_key.data'])
        printed = output.getvalue()
        tail = printed[printed.index('Recovery receipt: '):].splitlines()[1:]
        self.assertEqual(tail, [
            'Data is retained. Access has NOT yet been revoked. Run and review terraform plan -destroy, then apply that destroy plan. Do not run an ordinary apply after detaching.',
            'The detached S3 buckets stay in the account. To remove them, after applying the destroy plan, run:',
            '  aws s3api delete-bucket --bucket acme-data --region eu-north-1',
            '  aws s3api delete-bucket --bucket acme-logs --region eu-north-1',
            'AWS refuses to delete a bucket that still holds any object or object version, so a bucket with data stays. Keep it, or erase that data on purpose as the README describes.'])
        self.assertNotIn('--force', printed)

    def test_missing_inventory_is_refused_and_says_how_to_record_it(self):
        state = copy.deepcopy(self.state)
        state['resources'] = [resource for resource in state['resources']
                              if resource['type'] != 'terraform_data']
        with self.assertRaises(RuntimeError) as raised:
            retention.installed_inventory(state, 'module.deployment')
        message = str(raised.exception)
        self.assertIn('no module.deployment.terraform_data.retention_inventory', message)
        self.assertIn("terraform apply -target='module.deployment.terraform_data.retention_inventory'", message)
        self.assertIn('--module-address', message)
        self.assertTrue(message.endswith('nothing detached'))
        # The child module's marker does not stand in for a root install's.
        with self.assertRaisesRegex(RuntimeError, 'no terraform_data.retention_inventory'):
            retention.installed_inventory(self.state, '')


if __name__ == '__main__':
    unittest.main()
