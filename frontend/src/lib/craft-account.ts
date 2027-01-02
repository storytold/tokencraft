// Generated from craft-ecosystem/src/account. Edit the source there.
// Hosts supply their configured manager URL. In Hub the first action uses
// a local handoff. The devices link must go directly to the issuer.
export const accountCopy = {
  manage: "Manage Craft ID",
  activity: "Devices & activity",
  sessions: "Manage Craft ID sessions",
  otherApps: "You may still be signed in to other Craft apps.",
  manager: "Account Manager",
};

export function sessionsUrl(manager = "") {
  return manager ? manager.split("#")[0] + "#sessions" : "";
}

export function accountActions(manager = "", issuerManager = manager) {
  if (!manager) return [];
  return [
    { id: "manage", label: accountCopy.manage, href: manager },
    { id: "activity", label: accountCopy.activity, href: sessionsUrl(issuerManager || manager) },
  ];
}

export const accountCatalogs = {
  "es": {
    "Manage Craft ID": "Gestionar Craft ID",
    "Devices & activity": "Dispositivos y actividad",
    "Manage Craft ID sessions": "Gestionar sesiones de Craft ID",
    "You may still be signed in to other Craft apps.": "Es posible que sigas conectado en otras aplicaciones de Craft.",
    "Account Manager": "Administrador de cuentas"
  },
  "de": {
    "Manage Craft ID": "Craft ID verwalten",
    "Devices & activity": "Geräte und Aktivitäten",
    "Manage Craft ID sessions": "Craft ID-Sitzungen verwalten",
    "You may still be signed in to other Craft apps.": "Du bist möglicherweise noch bei anderen Craft-Apps angemeldet.",
    "Account Manager": "Kontoverwaltung"
  },
  "fr": {
    "Manage Craft ID": "Gérer Craft ID",
    "Devices & activity": "Appareils et activité",
    "Manage Craft ID sessions": "Gérer les sessions Craft ID",
    "You may still be signed in to other Craft apps.": "Votre session peut rester ouverte dans d’autres applications Craft.",
    "Account Manager": "Gestion du compte"
  },
  "pt-BR": {
    "Manage Craft ID": "Gerenciar Craft ID",
    "Devices & activity": "Dispositivos e atividade",
    "Manage Craft ID sessions": "Gerenciar sessões do Craft ID",
    "You may still be signed in to other Craft apps.": "Você ainda pode estar conectado a outros aplicativos Craft.",
    "Account Manager": "Gerenciador de contas"
  }
};
