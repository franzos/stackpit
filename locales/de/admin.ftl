# Admin-Oberfläche: die Seite für nicht zugeordnete Projekte
# (templates/admin_unassigned.html). Nutzt nav-project für die Spalte "Projekt".
# Diese Seite hat einen byte-identischen Snapshot-Test; nur die englischen Werte
# müssen exakt übereinstimmen. Trennzeichen (›, -) bleiben im Template.
admin-unassigned-title = Nicht zugeordnete Projekte - Stackpit
admin-breadcrumb-admin = Admin
admin-unassigned-heading = Nicht zugeordnete Projekte
admin-unassigned-subtitle = Projekte, die ohne Organisation automatisch registriert wurden. Ordne sie einer echten Organisation zu.
admin-unassigned-empty = Keine nicht zugeordneten Projekte. Alle Projekte gehören zu einer echten Organisation.
admin-col-source = Quelle
admin-col-assign = Organisation zuordnen
admin-id-prefix = id:
admin-no-orgs = Keine Organisationen verfügbar
admin-assign = Zuordnen

admin-users-title = Benutzer - Stackpit
admin-users-heading = Benutzer
admin-users-subtitle = Konten, die sich über SSO angemeldet haben. Beim Entfernen einer E-Mail-Adresse bleiben das Konto und seine Mitgliedschaften erhalten.
admin-users-empty = Noch keine Benutzer. Konten erscheinen nach ihrer ersten SSO-Anmeldung.
admin-users-count = { $count ->
    [one] { $count } Benutzer
   *[other] { $count } Benutzer
}
admin-users-pagination-label = Benutzerseiten
admin-users-col-id = ID
admin-users-col-issuer = Aussteller
admin-users-col-subject = Subjekt
admin-users-col-email = E-Mail
admin-users-col-name = Name
admin-users-col-last-seen = Zuletzt gesehen
admin-users-clear-email = E-Mail entfernen
admin-nav-users = Benutzer
admin-nav-unassigned = Nicht zugeordnete Projekte

# Kommerzielle Lizenzseite (templates/admin_license.html).
license-watermark = Lizenziert für
license-page-title = Lizenz
license-intro = Lizenz der kommerziellen Stufe für diese Installation. Lokal und offline geprüft, es verlassen keine Daten den Server.
license-status = Status
license-customer = Kunde
license-contact = Kontakt
license-issued = Ausgestellt
license-expires = Läuft ab
license-lifetime = Unbegrenzt
license-max-orgs = Maximale Organisationen
license-tier = Tarif
license-unlocked-features = Freigeschaltete Funktionen
license-none = Keine
license-no-license = Es ist keine kommerzielle Lizenz aktiv. Dieser Build läuft in der Open-Source-Stufe.
license-activate-heading = Lizenz aktivieren
license-activate-intro = Fügen Sie das Lizenz-Blob ein, das Sie vom Vertrieb erhalten haben. Die Aktivierung erfolgt lokal, die Signatur wird gegen den in diese Binärdatei eingebetteten öffentlichen Schlüssel geprüft. Es wird nichts über das Netzwerk gesendet.
license-key-label = Lizenzschlüssel
license-key-placeholder = Fügen Sie hier Ihren Base64-Lizenzschlüssel ein...
license-activate = Aktivieren
license-replace = Lizenz ersetzen
license-deactivate = Deaktivieren
license-back = Zurück zur Verwaltung
