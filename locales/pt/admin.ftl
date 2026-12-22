# Interface de administração: a página de projetos não atribuídos
# (templates/admin_unassigned.html). Reutiliza nav-project para a coluna
# "Projeto". Esta página tem um teste de snapshot byte-a-byte; apenas os valores
# em inglês têm de coincidir exatamente. Os separadores (›, -) ficam no template.
admin-unassigned-title = Projetos não atribuídos - Stackpit
admin-breadcrumb-admin = Admin
admin-unassigned-heading = Projetos não atribuídos
admin-unassigned-subtitle = Projetos registados automaticamente sem uma organização. Reatribua-os a uma organização real.
admin-unassigned-empty = Não há projetos não atribuídos. Todos os projetos pertencem a uma organização real.
admin-col-source = Origem
admin-col-assign = Atribuir à organização
admin-id-prefix = id:
admin-no-orgs = Nenhuma organização disponível
admin-assign = Atribuir

admin-users-title = Utilizadores - Stackpit
admin-users-heading = Utilizadores
admin-users-subtitle = Contas que iniciaram sessão através de SSO. Limpar um e-mail mantém a conta e as respetivas associações.
admin-users-empty = Ainda não há utilizadores. As contas aparecem após o primeiro início de sessão SSO.
admin-users-count = { $count ->
    [one] { $count } utilizador
   *[other] { $count } utilizadores
}
admin-users-pagination-label = Páginas de utilizadores
admin-users-col-id = ID
admin-users-col-issuer = Emissor
admin-users-col-subject = Sujeito
admin-users-col-email = E-mail
admin-users-col-name = Nome
admin-users-col-last-seen = Visto pela última vez
admin-users-clear-email = Limpar e-mail
admin-nav-users = Utilizadores
admin-nav-unassigned = Projetos não atribuídos

# Página de licença comercial (templates/admin_license.html).
license-watermark = Licenciado para
license-page-title = Licença
license-intro = Licença de nível comercial para esta instalação. Verificada localmente e offline; nenhum dado sai do servidor.
license-status = Estado
license-customer = Cliente
license-contact = Contacto
license-issued = Emitida
license-expires = Expira
license-lifetime = Vitalícia
license-max-orgs = Máximo de organizações
license-unlocked-features = Funcionalidades desbloqueadas
license-none = Nenhuma
license-no-license = Não há nenhuma licença comercial ativa. Esta versão funciona no nível open-source.
license-activate-heading = Ativar licença
license-activate-intro = Cole o blob de licença que recebeu do departamento de vendas. A ativação é local, a assinatura é verificada com a chave pública integrada neste binário. Nada é enviado pela rede.
license-key-label = Chave de licença
license-key-placeholder = Cole aqui a sua chave de licença em base64...
license-activate = Ativar
license-replace = Substituir licença
license-deactivate = Desativar
license-back = Voltar à administração
license-tier = Plano
