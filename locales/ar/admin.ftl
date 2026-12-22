# واجهة المسؤول: صفحة المشاريع غير المعيّنة (templates/admin_unassigned.html).
# تعيد استخدام nav-project لعنوان عمود "المشروع".
admin-unassigned-title = المشاريع غير المعيّنة - Stackpit
admin-breadcrumb-admin = المسؤول
admin-unassigned-heading = المشاريع غير المعيّنة
admin-unassigned-subtitle = مشاريع سُجّلت تلقائيًا دون مؤسسة. أعد تعيينها إلى مؤسسة حقيقية.
admin-unassigned-empty = لا توجد مشاريع غير معيّنة. جميع المشاريع تنتمي إلى مؤسسة حقيقية.
admin-col-source = المصدر
admin-col-assign = التعيين إلى مؤسسة
admin-id-prefix = id:
admin-no-orgs = لا توجد مؤسسات متاحة
admin-assign = تعيين

admin-users-title = المستخدمون - Stackpit
admin-users-heading = المستخدمون
admin-users-subtitle = حسابات سجّلت الدخول عبر SSO. يؤدي مسح البريد الإلكتروني إلى الإبقاء على الحساب وعضوياته.
admin-users-empty = لا يوجد مستخدمون بعد. تظهر الحسابات بعد أول تسجيل دخول عبر SSO.
admin-users-count = { $count ->
    [zero] لا مستخدمين
    [one] مستخدم واحد
    [two] مستخدمان
    [few] { $count } مستخدمين
    [many] { $count } مستخدمًا
   *[other] { $count } مستخدم
}
admin-users-pagination-label = صفحات المستخدمين
admin-users-col-id = المعرّف
admin-users-col-issuer = المُصدِر
admin-users-col-subject = الموضوع
admin-users-col-email = البريد الإلكتروني
admin-users-col-name = الاسم
admin-users-col-last-seen = آخر ظهور
admin-users-clear-email = مسح البريد الإلكتروني
admin-nav-users = المستخدمون
admin-nav-unassigned = المشاريع غير المعيّنة

# صفحة الترخيص التجاري (templates/admin_license.html).
license-watermark = مرخّص لـ
license-page-title = الترخيص
license-intro = ترخيص من الفئة التجارية لهذا التثبيت. يُتحقَّق منه محليًا دون اتصال، ولا تغادر أي بيانات الخادم.
license-status = الحالة
license-customer = العميل
license-contact = جهة الاتصال
license-issued = تاريخ الإصدار
license-expires = تاريخ الانتهاء
license-lifetime = مدى الحياة
license-max-orgs = الحد الأقصى للمؤسسات
license-unlocked-features = الميزات المفتوحة
license-none = لا شيء
license-no-license = لا يوجد ترخيص تجاري نشط. يعمل هذا الإصدار على المستوى مفتوح المصدر.
license-activate-heading = تفعيل الترخيص
license-activate-intro = الصق كتلة الترخيص التي تلقيتها من المبيعات. يجري التفعيل محليًا، ويُتحقَّق من التوقيع مقابل المفتاح العام المُضمَّن في هذا الملف الثنائي. لا يُرسَل شيء عبر الشبكة.
license-key-label = مفتاح الترخيص
license-key-placeholder = الصق مفتاح الترخيص بترميز base64 هنا...
license-activate = تفعيل
license-replace = استبدال الترخيص
license-deactivate = إلغاء التفعيل
license-back = العودة إلى الإدارة
license-tier = الخطة
