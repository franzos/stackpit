# ส่วนผู้ดูแลระบบ: หน้าโปรเจกต์ที่ยังไม่ได้กำหนด (templates/admin_unassigned.html)
# ใช้ nav-project สำหรับหัวคอลัมน์ "Project" หน้านี้มีการทดสอบสแนปช็อตแบบ
# byte-identical (admin.rs snapshot_tests) ค่าตรงนี้ต้องตรงกับต้นฉบับ
# สัญลักษณ์คั่น (›, -) คงไว้ตามเดิม
admin-unassigned-title = โปรเจกต์ที่ยังไม่ได้กำหนด - Stackpit
admin-breadcrumb-admin = ผู้ดูแลระบบ
admin-unassigned-heading = โปรเจกต์ที่ยังไม่ได้กำหนด
admin-unassigned-subtitle = โปรเจกต์ที่ลงทะเบียนอัตโนมัติโดยไม่มีองค์กร กำหนดใหม่ให้กับองค์กรจริง
admin-unassigned-empty = ไม่มีโปรเจกต์ที่ยังไม่ได้กำหนด ทุกโปรเจกต์อยู่ในองค์กรจริงแล้ว
admin-col-source = แหล่งที่มา
admin-col-assign = กำหนดให้องค์กร
admin-id-prefix = id:
admin-no-orgs = ไม่มีองค์กรให้เลือก
admin-assign = กำหนด

admin-users-title = ผู้ใช้ - Stackpit
admin-users-heading = ผู้ใช้
admin-users-subtitle = บัญชีที่ลงชื่อเข้าใช้ผ่าน SSO การล้างอีเมลจะยังคงเก็บบัญชีและการเป็นสมาชิกไว้
admin-users-empty = ยังไม่มีผู้ใช้ บัญชีจะปรากฏหลังจากลงชื่อเข้าใช้ผ่าน SSO ครั้งแรก
admin-users-count = { $count ->
   *[other] ผู้ใช้ { $count } คน
}
admin-users-pagination-label = หน้ารายชื่อผู้ใช้
admin-users-col-id = ID
admin-users-col-issuer = ผู้ออกโทเค็น
admin-users-col-subject = ตัวระบุผู้ใช้
admin-users-col-email = อีเมล
admin-users-col-name = ชื่อ
admin-users-col-last-seen = พบล่าสุด
admin-users-clear-email = ล้างอีเมล
admin-nav-users = ผู้ใช้
admin-nav-unassigned = โปรเจกต์ที่ยังไม่ได้กำหนด

# หน้าใบอนุญาตเชิงพาณิชย์ (templates/admin_license.html)
license-watermark = ได้รับอนุญาตให้ใช้งานโดย
license-page-title = ใบอนุญาต
license-intro = ใบอนุญาตระดับเชิงพาณิชย์สำหรับการติดตั้งนี้ ตรวจสอบภายในเครื่องแบบออฟไลน์ ไม่มีข้อมูลออกจากเซิร์ฟเวอร์
license-status = สถานะ
license-customer = ลูกค้า
license-contact = ผู้ติดต่อ
license-issued = ออกเมื่อ
license-expires = หมดอายุ
license-lifetime = ตลอดชีพ
license-max-orgs = จำนวนองค์กรสูงสุด
license-unlocked-features = ฟีเจอร์ที่ปลดล็อกแล้ว
license-none = ไม่มี
license-no-license = ยังไม่มีใบอนุญาตเชิงพาณิชย์ที่เปิดใช้งาน บิลด์นี้ทำงานในระดับโอเพนซอร์ส
license-activate-heading = เปิดใช้งานใบอนุญาต
license-activate-intro = วางข้อมูลใบอนุญาตที่คุณได้รับจากฝ่ายขาย การเปิดใช้งานทำงานในเครื่อง ลายเซ็นจะถูกตรวจสอบกับกุญแจสาธารณะที่ฝังอยู่ในไบนารีนี้ ไม่มีการส่งข้อมูลใด ๆ ผ่านเครือข่าย
license-key-label = คีย์ใบอนุญาต
license-key-placeholder = วางคีย์ใบอนุญาตแบบ base64 ของคุณที่นี่...
license-activate = เปิดใช้งาน
license-replace = เปลี่ยนใบอนุญาต
license-deactivate = ปิดใช้งาน
license-back = กลับไปยังผู้ดูแลระบบ
license-tier = แพ็กเกจ
