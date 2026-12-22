# Superficie de administración: la página de proyectos sin asignar
# (templates/admin_unassigned.html). Reutiliza nav-project para la columna
# "Proyecto". Los separadores (›, -) permanecen en el template.
admin-unassigned-title = Proyectos sin asignar - Stackpit
admin-breadcrumb-admin = Administración
admin-unassigned-heading = Proyectos sin asignar
admin-unassigned-subtitle = Proyectos registrados automáticamente sin una organización. Reasígnalos a una organización real.
admin-unassigned-empty = No hay proyectos sin asignar. Todos los proyectos pertenecen a una organización real.
admin-col-source = Origen
admin-col-assign = Asignar a organización
admin-id-prefix = id:
admin-no-orgs = No hay organizaciones disponibles
admin-assign = Asignar

admin-users-title = Usuarios - Stackpit
admin-users-heading = Usuarios
admin-users-subtitle = Cuentas que iniciaron sesión mediante SSO. Borrar un correo electrónico conserva la cuenta y sus membresías.
admin-users-empty = Todavía no hay usuarios. Las cuentas aparecen tras su primer inicio de sesión SSO.
admin-users-count = { $count ->
    [one] { $count } usuario
   *[other] { $count } usuarios
}
admin-users-pagination-label = Páginas de usuarios
admin-users-col-id = ID
admin-users-col-issuer = Emisor
admin-users-col-subject = Sujeto
admin-users-col-email = Correo electrónico
admin-users-col-name = Nombre
admin-users-col-last-seen = Visto por última vez
admin-users-clear-email = Borrar correo
admin-nav-users = Usuarios
admin-nav-unassigned = Proyectos sin asignar

# Página de licencia comercial (templates/admin_license.html).
license-watermark = Con licencia para
license-page-title = Licencia
license-intro = Licencia de nivel comercial para esta instalación. Se verifica localmente y sin conexión; ningún dato sale del servidor.
license-status = Estado
license-customer = Cliente
license-contact = Contacto
license-issued = Emitida
license-expires = Vence
license-lifetime = Vitalicia
license-max-orgs = Máximo de organizaciones
license-unlocked-features = Funciones desbloqueadas
license-none = Ninguna
license-no-license = No hay ninguna licencia comercial activa. Esta compilación funciona en el nivel de código abierto.
license-activate-heading = Activar licencia
license-activate-intro = Pegue el blob de licencia que recibió del equipo de ventas. La activación se ejecuta localmente, la firma se verifica con la clave pública incorporada en este binario. No se envía nada por la red.
license-key-label = Clave de licencia
license-key-placeholder = Pegue aquí su clave de licencia en base64...
license-activate = Activar
license-replace = Reemplazar licencia
license-deactivate = Desactivar
license-back = Volver a la administración
license-tier = Plan
