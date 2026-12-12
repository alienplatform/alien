provider "aws" {
  region = var.region
  default_tags {
    tags = { Installation = var.name }
  }
}

data "aws_availability_zones" "available" {
  count = var.vpc_id == null ? 1 : 0
  state = "available"
  filter {
    name   = "zone-type"
    values = ["availability-zone"]
  }
}

module "vpc" {
  source  = "terraform-aws-modules/vpc/aws"
  version = "6.9.0"
  count   = var.vpc_id == null ? 1 : 0

  name                 = var.name
  cidr                 = "10.40.0.0/16"
  azs                  = slice(data.aws_availability_zones.available[0].names, 0, 2)
  private_subnets      = ["10.40.0.0/20", "10.40.16.0/20"]
  public_subnets       = ["10.40.32.0/24", "10.40.33.0/24"]
  private_subnet_tags  = { "kubernetes.io/role/internal-elb" = "1" }
  public_subnet_tags   = { "kubernetes.io/role/elb" = "1" }
  enable_nat_gateway   = true
  single_nat_gateway   = true
  enable_dns_hostnames = true
}

locals {
  vpc_id  = var.vpc_id == null ? module.vpc[0].vpc_id : var.vpc_id
  subnets = var.vpc_id == null ? module.vpc[0].private_subnets : var.private_subnet_ids
}

module "eks-pod-identity" {
  source  = "terraform-aws-modules/eks-pod-identity/aws"
  version = "2.12.0"

  name                      = "${var.name}-ebs"
  attach_aws_ebs_csi_policy = true
}

module "eks" {
  source  = "terraform-aws-modules/eks/aws"
  version = "21.30.2"

  name                                     = var.name
  kubernetes_version                       = "1.35"
  vpc_id                                   = local.vpc_id
  subnet_ids                               = local.subnets
  endpoint_public_access                   = true
  enable_cluster_creator_admin_permissions = true
  enable_irsa                              = false
  encryption_config                        = null

  addons = {
    vpc-cni = {
      before_compute       = true
      configuration_values = jsonencode({ enableNetworkPolicy = "true" })
    }
    kube-proxy             = {}
    coredns                = {}
    eks-pod-identity-agent = { before_compute = true }
    aws-ebs-csi-driver = {
      pod_identity_association = [{
        role_arn        = module.eks-pod-identity.iam_role_arn
        service_account = "ebs-csi-controller-sa"
      }]
    }
  }

  eks_managed_node_groups = {
    acme = {
      instance_types = ["t3.large"]
      min_size       = 1
      desired_size   = 1
      max_size       = 2
    }
  }
}

module "database_access" {
  source  = "terraform-aws-modules/security-group/aws"
  version = "6.0.0"

  name   = "${var.name}-postgres"
  vpc_id = local.vpc_id
  ingress_rules = {
    nodes = {
      referenced_security_group_id = module.eks.node_security_group_id
      from_port                    = 5432
      to_port                      = 5432
    }
  }
}

locals {
  database = {
    deletion_protection         = var.deletion_protection
    skip_final_snapshot         = !var.final_snapshot
    storage_encrypted           = true
    publicly_accessible         = false
    manage_master_user_password = true
  }
}

module "rds" {
  source  = "terraform-aws-modules/rds/aws"
  version = "7.2.2"

  identifier                       = var.name
  engine                           = "postgres"
  engine_version                   = "16"
  instance_class                   = "db.t4g.micro"
  allocated_storage                = 20
  storage_type                     = "gp3"
  storage_encrypted                = local.database.storage_encrypted
  publicly_accessible              = local.database.publicly_accessible
  create_db_subnet_group           = true
  subnet_ids                       = local.subnets
  vpc_security_group_ids           = [module.database_access.id]
  create_db_parameter_group        = false
  create_db_option_group           = false
  db_name                          = "acme"
  username                         = "acme_admin"
  manage_master_user_password      = local.database.manage_master_user_password
  backup_retention_period          = 7
  deletion_protection              = local.database.deletion_protection
  skip_final_snapshot              = local.database.skip_final_snapshot
  final_snapshot_identifier_prefix = "final"
  copy_tags_to_snapshot            = true
}
