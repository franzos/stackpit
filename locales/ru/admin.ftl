# Административная поверхность: страница неназначенных проектов
# (templates/admin_unassigned.html). Использует nav-project для столбца "Проект".
# У этой страницы есть побайтовый снапшот-тест; только английские значения
# должны точно совпадать. Разделители (›, -) остаются в шаблоне.
admin-unassigned-title = Неназначенные проекты - Stackpit
admin-breadcrumb-admin = Администрирование
admin-unassigned-heading = Неназначенные проекты
admin-unassigned-subtitle = Проекты, автоматически зарегистрированные без организации. Переназначьте их в настоящую организацию.
admin-unassigned-empty = Нет неназначенных проектов. Все проекты принадлежат настоящей организации.
admin-col-source = Источник
admin-col-assign = Назначить организации
admin-id-prefix = id:
admin-no-orgs = Нет доступных организаций
admin-assign = Назначить

admin-users-title = Пользователи - Stackpit
admin-users-heading = Пользователи
admin-users-subtitle = Учётные записи, которые входили через SSO. После удаления адреса эл. почты учётная запись и её членства сохраняются.
admin-users-empty = Пользователей пока нет. Учётные записи появляются после первого входа через SSO.
admin-users-count = { $count ->
    [one] { $count } пользователь
    [few] { $count } пользователя
    [many] { $count } пользователей
   *[other] { $count } пользователя
}
admin-users-pagination-label = Страницы пользователей
admin-users-col-id = ID
admin-users-col-issuer = Издатель
admin-users-col-subject = Субъект
admin-users-col-email = Эл. почта
admin-users-col-name = Имя
admin-users-col-last-seen = Последний вход
admin-users-clear-email = Удалить эл. почту
admin-nav-users = Пользователи
admin-nav-unassigned = Неназначенные проекты

# Страница коммерческой лицензии (templates/admin_license.html).
license-watermark = Лицензировано для
license-page-title = Лицензия
license-intro = Лицензия коммерческого уровня для этой установки. Проверяется локально и офлайн, данные не покидают сервер.
license-status = Статус
license-customer = Клиент
license-contact = Контакт
license-issued = Выдана
license-expires = Истекает
license-lifetime = Бессрочная
license-max-orgs = Максимум организаций
license-unlocked-features = Открытые возможности
license-none = Нет
license-no-license = Активная коммерческая лицензия отсутствует. Эта сборка работает на уровне с открытым исходным кодом.
license-activate-heading = Активация лицензии
license-activate-intro = Вставьте фрагмент лицензии, полученный от отдела продаж. Активация выполняется локально, подпись проверяется по встроенному в этот бинарный файл открытому ключу. По сети ничего не передаётся.
license-key-label = Ключ лицензии
license-key-placeholder = Вставьте сюда ваш ключ лицензии в base64...
license-activate = Активировать
license-replace = Заменить лицензию
license-deactivate = Деактивировать
license-back = Назад к администрированию
license-tier = Тариф
