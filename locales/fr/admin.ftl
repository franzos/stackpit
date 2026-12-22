# Interface d'administration : la page des projets non attribués
# (templates/admin_unassigned.html). Réutilise nav-project pour la colonne « Projet ».
admin-unassigned-title = Projets non attribués - Stackpit
admin-breadcrumb-admin = Admin
admin-unassigned-heading = Projets non attribués
admin-unassigned-subtitle = Projets enregistrés automatiquement sans organisation. Réattribuez-les à une véritable organisation.
admin-unassigned-empty = Aucun projet non attribué. Tous les projets appartiennent à une véritable organisation.
admin-col-source = Source
admin-col-assign = Attribuer à une organisation
admin-id-prefix = id :
admin-no-orgs = Aucune organisation disponible
admin-assign = Attribuer

admin-users-title = Utilisateurs - Stackpit
admin-users-heading = Utilisateurs
admin-users-subtitle = Comptes connectés via SSO. Effacer une adresse e-mail conserve le compte et ses adhésions.
admin-users-empty = Aucun utilisateur pour l'instant. Les comptes apparaissent après leur première connexion SSO.
admin-users-count = { $count ->
    [one] { $count } utilisateur
   *[other] { $count } utilisateurs
}
admin-users-pagination-label = Pages des utilisateurs
admin-users-col-id = ID
admin-users-col-issuer = Émetteur
admin-users-col-subject = Sujet
admin-users-col-email = E-mail
admin-users-col-name = Nom
admin-users-col-last-seen = Dernière apparition
admin-users-clear-email = Effacer l'e-mail
admin-nav-users = Utilisateurs
admin-nav-unassigned = Projets non attribués

# Page de licence commerciale (templates/admin_license.html).
license-watermark = Sous licence pour
license-page-title = Licence
license-intro = Licence de niveau commercial pour cette installation. Vérifiée localement et hors ligne, aucune donnée ne quitte le serveur.
license-status = Statut
license-customer = Client
license-contact = Contact
license-issued = Émise
license-expires = Expire
license-lifetime = À vie
license-max-orgs = Nombre maximal d'organisations
license-unlocked-features = Fonctionnalités débloquées
license-none = Aucune
license-no-license = Aucune licence commerciale n'est active. Cette version fonctionne au niveau open source.
license-activate-heading = Activer une licence
license-activate-intro = Collez le blob de licence que vous avez reçu du service commercial. L'activation s'effectue localement, la signature est vérifiée avec la clé publique intégrée à ce binaire. Rien n'est envoyé sur le réseau.
license-key-label = Clé de licence
license-key-placeholder = Collez ici votre clé de licence en base64...
license-activate = Activer
license-replace = Remplacer la licence
license-deactivate = Désactiver
license-back = Retour à l'administration
license-tier = Formule
