mock_provider "aws" {
  mock_data "aws_eks_clusters" {
    defaults = { names = [] }
  }
  mock_data "aws_availability_zones" {
    defaults = { names = ["us-east-2a", "us-east-2b"] }
  }
}
mock_provider "http" {
  mock_data "http" {
    defaults = { response_body = "test CA" }
  }
}
mock_provider "kubernetes" {}
mock_provider "helm" {}
mock_provider "random" {}

override_module {
  target = module.eks
  outputs = {
    cluster_certificate_authority_data = "Y2E="
    cluster_name                       = "northwind"
    cluster_endpoint                   = "https://cluster.example.com"
    node_security_group_id             = "sg-1234"
  }
}
override_module {
  target = module.eks-pod-identity
}
override_module {
  target = module.database_access
}
override_module {
  target = module.vpc
  outputs = {
    vpc_id          = "vpc-new"
    private_subnets = ["subnet-a", "subnet-b"]
  }
}

variables {
  name       = "northwind"
  region     = "us-east-2"
  chart      = "acme"
  namespace  = "globex"
  registry   = "registry.example.com/v-acme"
  setup_code = "unused"
}

run "new_vpc" {
  command = plan
  assert {
    condition     = length(data.kubernetes_secret_v1.pull) == 0 && length(data.kubernetes_service_v1.api) == 0
    error_message = "The initial plan cannot read a cluster that does not exist."
  }
  assert {
    condition     = length(module.vpc) == 1 && local.vpc_id == "vpc-new" && local.subnets == tolist(["subnet-a", "subnet-b"])
    error_message = "Use the new VPC's private subnets."
  }
}

run "existing_vpc" {
  command = plan
  variables {
    vpc_id             = "vpc-existing"
    private_subnet_ids = ["subnet-x", "subnet-y"]
  }
  assert {
    condition     = length(module.vpc) == 0 && local.vpc_id == var.vpc_id && local.subnets == var.private_subnet_ids
    error_message = "Reuse the supplied network without creating a VPC."
  }
}

run "safe_defaults" {
  command = plan
  assert {
    condition = alltrue([
      local.database.deletion_protection,
      !local.database.skip_final_snapshot,
      local.database.storage_encrypted,
      !local.database.publicly_accessible,
      local.database.manage_master_user_password,
      local.postgres.external.sslmode == "verify-full",
      local.postgres.external.user != "acme_admin",
      kubernetes_storage_class_v1.gp3.reclaim_policy == "Delete",
    ])
    error_message = "Protect the database, take a final snapshot and verify its TLS identity."
  }
}

run "missing_subnets" {
  command = plan
  variables {
    vpc_id = "vpc-existing"
  }
  expect_failures = [var.private_subnet_ids]
}

run "cluster_before_install" {
  command = plan
  override_data {
    target = data.aws_eks_clusters.region
    values = { names = ["northwind"] }
  }
  override_data {
    target = data.kubernetes_service_v1.api
    values = {
      metadata = {
        uid = ""
      }
    }
  }
  assert {
    condition     = length(data.kubernetes_secret_v1.pull) == 1 && local.api.uid == ""
    error_message = "Check for the pull Secret and handle an absent Service after cluster creation."
  }
}
