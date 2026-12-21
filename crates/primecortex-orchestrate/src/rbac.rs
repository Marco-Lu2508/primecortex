//! Multi-user RBAC & department isolation policy (#13).
//!
//! Fail-closed: cross-department access is denied unless the principal is an
//! `Admin` or explicitly belongs to the target department.

use serde::{Deserialize, Serialize};

/// Role assigned to a human or service principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RbacRole {
    Viewer,
    Member,
    Lead,
    Admin,
}

/// Protected action class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Read,
    Write,
    Approve,
    ManageTeams,
    ManagePolicy,
    ManageSecrets,
    ManageUsers,
    DeleteData,
}

/// Authenticated principal evaluated against [`authorize`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    pub id: String,
    pub role: RbacRole,
    #[serde(default)]
    pub departments: Vec<String>,
}

/// Deterministic fail-closed authorization check.
#[must_use]
pub fn authorize(
    principal: &Principal,
    permission: Permission,
    target_department: Option<&str>,
) -> bool {
    if principal.role == RbacRole::Admin {
        return true;
    }
    if let Some(dept) = target_department
        && (dept.trim().is_empty()
            || !principal
                .departments
                .iter()
                .any(|d| d.eq_ignore_ascii_case(dept)))
    {
        return false;
    }
    matches!(
        (principal.role, permission),
        (RbacRole::Viewer, Permission::Read)
            | (RbacRole::Member, Permission::Read | Permission::Write)
            | (
                RbacRole::Lead,
                Permission::Read
                    | Permission::Write
                    | Permission::Approve
                    | Permission::ManageTeams,
            )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_roles_and_department_isolation_fail_closed() {
        let eng_lead = Principal {
            id: "u1".into(),
            role: RbacRole::Lead,
            departments: vec!["engineering".into()],
        };
        assert!(authorize(
            &eng_lead,
            Permission::Approve,
            Some("engineering")
        ));
        assert!(!authorize(&eng_lead, Permission::Approve, Some("finance")));
        assert!(!authorize(
            &eng_lead,
            Permission::ManageSecrets,
            Some("engineering")
        ));

        let admin = Principal {
            id: "a1".into(),
            role: RbacRole::Admin,
            departments: Vec::new(),
        };
        assert!(authorize(&admin, Permission::DeleteData, Some("finance")));
    }
}
