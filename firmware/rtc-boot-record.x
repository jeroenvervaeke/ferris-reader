SECTIONS
{
  .rtc_boot_record 0x50001fe8 (NOLOAD) :
  {
    . += 0x18;
  } > RTC_FAST
}
INSERT AFTER .rtc_fast.persistent;

ASSERT(ADDR(.rtc_boot_record) == 0x50001fe8,
       "bootloader RTC record moved");
ASSERT(ADDR(.rtc_boot_record) + SIZEOF(.rtc_boot_record) == 0x50002000,
       "bootloader RTC record is not fully reserved");
