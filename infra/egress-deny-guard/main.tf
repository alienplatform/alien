# What .github/workflows/egress-deny-guard.yml needs in AWS: the role it signs in as, the bucket
# its image bundle goes through, and the boundary every role of its stack carries.
#
# Use an account that holds nothing else. Applied by hand; the workflow never applies it.

terraform {
  required_version = ">= 1.5"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.0"
    }
  }
}

variable "account_id" {
  description = "The account the guard runs in. Any other is refused."
  type        = string
}

variable "region" {
  description = "The guard's one region, also the workflow's EGRESS_GUARD_AWS_REGION."
  type        = string
}

provider "aws" {
  region              = var.region
  allowed_account_ids = [var.account_id]
}

locals {
  # The workflow's STACK_NAME. Everything the stack makes is named after it. The role, its
  # boundary and the bucket are not, so the role can change none of the three.
  stack  = "egress-deny-guard"
  prefix = "egress-deny-guard/"

  iam    = "arn:aws:iam::${var.account_id}"
  lambda = "arn:aws:lambda:${var.region}:${var.account_id}"
  ec2    = "arn:aws:ec2:${var.region}:${var.account_id}"
  in_region = {
    StringEquals = { "aws:RequestedRegion" = var.region }
  }
}

resource "aws_iam_openid_connect_provider" "github" {
  url            = "https://token.actions.githubusercontent.com"
  client_id_list = ["sts.amazonaws.com"]
}

resource "aws_s3_bucket" "bundles" {
  bucket = "alien-egress-guard-${var.account_id}"
}

resource "aws_s3_bucket_public_access_block" "bundles" {
  bucket                  = aws_s3_bucket.bundles.id
  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

# A cancelled run can't remove its own bundle.
resource "aws_s3_bucket_lifecycle_configuration" "bundles" {
  bucket = aws_s3_bucket.bundles.id
  rule {
    id     = "expire-guard-bundles"
    status = "Enabled"
    filter {
      prefix = local.prefix
    }
    expiration {
      days = 1
    }
    abort_incomplete_multipart_upload {
      days_after_initiation = 1
    }
  }
}

# The most any role of the stack can do, whatever policy it is given: read the bundle, make the
# connector's network interfaces, write the VPC's flow log.
resource "aws_iam_policy" "boundary" {
  name = "alien-egress-guard-boundary"
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid      = "ReadBundle"
        Effect   = "Allow"
        Action   = "s3:GetObject"
        Resource = "${aws_s3_bucket.bundles.arn}/${local.prefix}*"
      },
      {
        Sid    = "ConnectorInterfaces"
        Effect = "Allow"
        Action = "ec2:CreateNetworkInterface"
        Resource = [
          "${local.ec2}:network-interface/*",
          "${local.ec2}:subnet/*",
          "${local.ec2}:security-group/*",
        ]
      },
      {
        Sid      = "TagConnectorInterfaces"
        Effect   = "Allow"
        Action   = "ec2:CreateTags"
        Resource = "${local.ec2}:network-interface/*"
        Condition = {
          StringEquals = { "ec2:CreateAction" = "CreateNetworkInterface" }
        }
      },
      {
        Sid    = "FlowLog"
        Effect = "Allow"
        Action = [
          "logs:CreateLogStream",
          "logs:DescribeLogGroups",
          "logs:DescribeLogStreams",
          "logs:PutLogEvents",
        ]
        Resource = "arn:aws:logs:${var.region}:${var.account_id}:log-group:${local.stack}-*"
      },
    ]
  })
}

resource "aws_iam_role" "guard" {
  name = "alien-egress-guard"
  # The workflow asks for 90 minutes.
  max_session_duration = 5400
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Federated = aws_iam_openid_connect_provider.github.arn }
      Action    = "sts:AssumeRoleWithWebIdentity"
      Condition = {
        StringEquals = {
          "token.actions.githubusercontent.com:aud"                 = "sts.amazonaws.com"
          "token.actions.githubusercontent.com:sub"                 = "repo:alienplatform/alien:environment:egress-deny-guard"
          "token.actions.githubusercontent.com:repository_id"       = "1180080897"
          "token.actions.githubusercontent.com:repository_owner_id" = "190038375"
          "token.actions.githubusercontent.com:job_workflow_ref"    = "alienplatform/alien/.github/workflows/egress-deny-guard.yml@refs/heads/main"
        }
      }
    }]
  })
}

resource "aws_iam_role_policy" "guard" {
  name = "guard"
  role = aws_iam_role.guard.id
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid      = "Bundle"
        Effect   = "Allow"
        Action   = ["s3:DeleteObject", "s3:GetObject", "s3:PutObject"]
        Resource = "${aws_s3_bucket.bundles.arn}/${local.prefix}*"
      },
      {
        Sid      = "BundleBucket"
        Effect   = "Allow"
        Action   = ["s3:GetBucketLocation", "s3:ListBucket"]
        Resource = aws_s3_bucket.bundles.arn
      },
      {
        Sid    = "Stack"
        Effect = "Allow"
        Action = [
          "cloudformation:CreateChangeSet",
          "cloudformation:DeleteChangeSet",
          "cloudformation:DeleteStack",
          "cloudformation:DescribeChangeSet",
          "cloudformation:DescribeStackEvents",
          "cloudformation:DescribeStacks",
          "cloudformation:ExecuteChangeSet",
          "cloudformation:ListStackResources",
        ]
        Resource = [
          "arn:aws:cloudformation:${var.region}:${var.account_id}:stack/${local.stack}/*",
          "arn:aws:cloudformation:${var.region}:aws:transform/LanguageExtensions",
        ]
      },
      {
        Sid       = "ReadTemplate"
        Effect    = "Allow"
        Action    = "cloudformation:GetTemplateSummary"
        Resource  = "*"
        Condition = local.in_region
      },
      # The stack makes a VPC of its own and removes it. EC2 has no names to hold these to.
      {
        Sid    = "Network"
        Effect = "Allow"
        Action = [
          "ec2:AllocateAddress",
          "ec2:AssociateRouteTable",
          "ec2:AttachInternetGateway",
          "ec2:AuthorizeSecurityGroupEgress",
          "ec2:AuthorizeSecurityGroupIngress",
          "ec2:CreateFlowLogs",
          "ec2:CreateInternetGateway",
          "ec2:CreateNatGateway",
          "ec2:CreateRoute",
          "ec2:CreateRouteTable",
          "ec2:CreateSecurityGroup",
          "ec2:CreateSubnet",
          "ec2:CreateTags",
          "ec2:CreateVpc",
          "ec2:DeleteFlowLogs",
          "ec2:DeleteInternetGateway",
          "ec2:DeleteNatGateway",
          "ec2:DeleteRoute",
          "ec2:DeleteRouteTable",
          "ec2:DeleteSecurityGroup",
          "ec2:DeleteSubnet",
          "ec2:DeleteTags",
          "ec2:DeleteVpc",
          "ec2:Describe*",
          "ec2:DetachInternetGateway",
          "ec2:DisassociateAddress",
          "ec2:DisassociateRouteTable",
          "ec2:ModifySubnetAttribute",
          "ec2:ModifyVpcAttribute",
          "ec2:ReleaseAddress",
          "ec2:RevokeSecurityGroupEgress",
          "ec2:RevokeSecurityGroupIngress",
        ]
        Resource  = "*"
        Condition = local.in_region
      },
      {
        Sid    = "FlowLogGroup"
        Effect = "Allow"
        Action = [
          "logs:CreateLogGroup",
          "logs:DeleteLogGroup",
          "logs:ListTagsForResource",
          "logs:PutRetentionPolicy",
          "logs:TagResource",
          "logs:UntagResource",
        ]
        Resource = "arn:aws:logs:${var.region}:${var.account_id}:log-group:${local.stack}-*"
      },
      {
        Sid       = "ListLogGroups"
        Effect    = "Allow"
        Action    = "logs:DescribeLogGroups"
        Resource  = "*"
        Condition = local.in_region
      },
      # A role is made, and given a policy, only with the boundary on it. Nothing here may change
      # or remove a boundary.
      {
        Sid    = "WriteBoundedRoles"
        Effect = "Allow"
        Action = [
          "iam:AttachRolePolicy",
          "iam:CreateRole",
          "iam:DeleteRolePolicy",
          "iam:DetachRolePolicy",
          "iam:PutRolePolicy",
        ]
        Resource = "${local.iam}:role/${local.stack}-*"
        Condition = {
          StringEquals = { "iam:PermissionsBoundary" = aws_iam_policy.boundary.arn }
        }
      },
      {
        Sid    = "Roles"
        Effect = "Allow"
        Action = [
          "iam:DeleteRole",
          "iam:GetRole",
          "iam:GetRolePolicy",
          "iam:ListAttachedRolePolicies",
          "iam:ListRolePolicies",
          "iam:TagRole",
          "iam:UntagRole",
        ]
        Resource = "${local.iam}:role/${local.stack}-*"
      },
      {
        Sid      = "PassRoles"
        Effect   = "Allow"
        Action   = "iam:PassRole"
        Resource = "${local.iam}:role/${local.stack}-*"
        Condition = {
          StringEquals = {
            "iam:PassedToService" = ["lambda.amazonaws.com", "vpc-flow-logs.amazonaws.com"]
          }
        }
      },
      {
        Sid    = "Policies"
        Effect = "Allow"
        Action = [
          "iam:CreatePolicy",
          "iam:DeletePolicy",
          "iam:DeletePolicyVersion",
          "iam:GetPolicy",
          "iam:GetPolicyVersion",
          "iam:ListEntitiesForPolicy",
          "iam:ListPolicyVersions",
          "iam:TagPolicy",
          "iam:UntagPolicy",
        ]
        Resource = "${local.iam}:policy/${local.stack}-*"
      },
      {
        Sid      = "ConnectorServiceRole"
        Effect   = "Allow"
        Action   = "iam:CreateServiceLinkedRole"
        Resource = "${local.iam}:role/aws-service-role/network-connectors.lambda.amazonaws.com/*"
        Condition = {
          StringEquals = { "iam:AWSServiceName" = "network-connectors.lambda.amazonaws.com" }
        }
      },
      {
        Sid    = "Images"
        Effect = "Allow"
        Action = [
          "lambda:CreateMicrovmAuthToken",
          "lambda:DeleteMicrovmImage",
          "lambda:DeleteMicrovmImageVersion",
          "lambda:GetMicrovm",
          "lambda:GetMicrovmImage",
          "lambda:GetMicrovmImageBuild",
          "lambda:GetMicrovmImageVersion",
          "lambda:ListMicrovmImageBuilds",
          "lambda:ListMicrovmImageVersions",
          "lambda:ListTags",
          "lambda:RunMicrovm",
          "lambda:TagResource",
          "lambda:TerminateMicrovm",
          "lambda:UpdateMicrovmImageVersion",
        ]
        Resource = "${local.lambda}:microvm-image:${local.stack}-*"
      },
      # AWS checks a create, and the tags given with it, against no resource.
      {
        Sid      = "CreateTagged"
        Effect   = "Allow"
        Action   = ["lambda:CreateMicrovmImage", "lambda:CreateNetworkConnector", "lambda:TagResource"]
        Resource = "*"
        Condition = {
          StringEquals = {
            "aws:RequestedRegion"       = var.region
            "aws:RequestTag/deployment" = local.stack
          }
        }
      },
      {
        Sid      = "Connectors"
        Effect   = "Allow"
        Action   = ["lambda:DeleteNetworkConnector", "lambda:GetNetworkConnector", "lambda:ListTags"]
        Resource = "${local.lambda}:network-connector:*"
        Condition = {
          StringEquals = { "aws:ResourceTag/deployment" = local.stack }
        }
      },
      {
        Sid    = "ListAndPassConnectors"
        Effect = "Allow"
        Action = [
          "lambda:ListMicrovmImages",
          "lambda:ListMicrovms",
          "lambda:ListNetworkConnectors",
          "lambda:PassNetworkConnector",
        ]
        Resource  = "*"
        Condition = local.in_region
      },
    ]
  })
}

output "role_arn" {
  description = "The workflow's secret EGRESS_GUARD_AWS_ROLE_ARN."
  value       = aws_iam_role.guard.arn
}

output "artifact_bucket" {
  description = "The workflow's secret EGRESS_GUARD_ARTIFACT_BUCKET."
  value       = aws_s3_bucket.bundles.bucket
}
