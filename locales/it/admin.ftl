# Superficie admin: la pagina dei progetti non assegnati
# (templates/admin_unassigned.html). Usa nav-project per l'intestazione della
# colonna "Progetto". Questa pagina ha uno snapshot test byte-identico; solo i
# valori inglesi devono corrispondere. I separatori (›, -) restano nel template.
admin-unassigned-title = Progetti non assegnati - Stackpit
admin-breadcrumb-admin = Admin
admin-unassigned-heading = Progetti non assegnati
admin-unassigned-subtitle = Progetti registrati automaticamente senza un'organizzazione. Riassegnali a un'organizzazione reale.
admin-unassigned-empty = Nessun progetto non assegnato. Tutti i progetti appartengono a un'organizzazione reale.
admin-col-source = Origine
admin-col-assign = Assegna a organizzazione
admin-id-prefix = id:
admin-no-orgs = Nessuna organizzazione disponibile
admin-assign = Assegna

admin-users-title = Utenti - Stackpit
admin-users-heading = Utenti
admin-users-subtitle = Account che hanno effettuato l'accesso tramite SSO. Cancellare un'email mantiene l'account e le sue appartenenze.
admin-users-empty = Ancora nessun utente. Gli account compaiono dopo il primo accesso SSO.
admin-users-count = { $count ->
    [one] { $count } utente
   *[other] { $count } utenti
}
admin-users-pagination-label = Pagine degli utenti
admin-users-col-id = ID
admin-users-col-issuer = Emittente
admin-users-col-subject = Soggetto
admin-users-col-email = Email
admin-users-col-name = Nome
admin-users-col-last-seen = Ultimo accesso
admin-users-clear-email = Cancella email
admin-nav-users = Utenti
admin-nav-unassigned = Progetti non assegnati

# Pagina della licenza commerciale (templates/admin_license.html).
license-watermark = Concesso in licenza a
license-page-title = Licenza
license-intro = Licenza di livello commerciale per questa installazione. Verificata localmente e offline, nessun dato lascia il server.
license-status = Stato
license-customer = Cliente
license-contact = Contatto
license-issued = Emessa
license-expires = Scade
license-lifetime = A vita
license-max-orgs = Organizzazioni massime
license-unlocked-features = Funzionalità sbloccate
license-none = Nessuna
license-no-license = Nessuna licenza commerciale è attiva. Questa build funziona al livello open source.
license-activate-heading = Attiva licenza
license-activate-intro = Incolla il blob di licenza che hai ricevuto dal team commerciale. L'attivazione avviene localmente, la firma viene verificata rispetto alla chiave pubblica integrata in questo binario. Nulla viene inviato in rete.
license-key-label = Chiave di licenza
license-key-placeholder = Incolla qui la tua chiave di licenza base64...
license-activate = Attiva
license-replace = Sostituisci licenza
license-deactivate = Disattiva
license-back = Torna all'amministrazione
license-tier = Piano
