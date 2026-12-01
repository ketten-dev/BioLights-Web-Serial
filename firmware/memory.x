/* RP2040 met 2 MB flash. De laatste twee 4 KB-sectoren zijn gereserveerd:
   - 0x1FE000: klok-logboek (tijd per kwartier, zie core/src/clocklog.rs)
   - 0x1FF000: configuratie (schema, labels, sensor)  - zie src/storage.rs */
MEMORY {
    BOOT2 : ORIGIN = 0x10000000, LENGTH = 0x100
    FLASH : ORIGIN = 0x10000100, LENGTH = 2048K - 0x100 - 8K
    RAM   : ORIGIN = 0x20000000, LENGTH = 264K
}
