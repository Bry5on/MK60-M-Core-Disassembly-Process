# dump_range.asm - self-advancing byte dumper for loop mode (`mfg-loop --data save` / GUI Loop).
#
# Purpose: copy [arg0..arg1] (inclusive) one byte at a time into the mailbox data buffer (up to
#          255 bytes per pass), advancing arg0 in place so the host loops until DONE=1.
#
# Contract: see bench/examples/asm/CONTRACT.md.
#
# IN   arg0   @MBOX+0x00  word   cursor = next address to read (routine advances it in place)
#      arg1   @MBOX+0x04  word   END = last address to read, INCLUSIVE
#      arg2   @MBOX+0x08  word   unused
#      arg3   @MBOX+0x0C  word   unused
# I/O  PASS   @MBOX+0x13  byte   1 in = SKIP dead byte in arg0; 0x55 out = window completed normally
# OUT  arg0   @MBOX+0x00  word   on fault = dead address (persisted before each read); else next cursor
#      STATUS @MBOX+0x10  byte   0x55 = ran this pass
#      COUNT  @MBOX+0x11  byte   bytes written this pass (0..255), updated incrementally
#      DONE   @MBOX+0x12  byte   0 = more passes; 1 = cursor passed END
#      PSR    @MBOX+0x14  word   elevation PSR (top byte 0x80 => S=1)
#      DATA   @MBOX+0x18  COUNT  bytes copied from cursor..

# ---- Save callee-saved r8..r15 (M-CORE ABI; preserves r0, r2, r8..r15) ----
subi   r0, 32
.hword 0x0078             # stm r8-r15, (r0)

# ---- Elevate via the mfcr-ss4 gate ----
movi   r14, 3
elevate:
mfcr   r1, ss4
mfcr   r1, psr
st.w   r1, (r5, 0x14)     # PSR -> MBOX+0x14 (top byte 0x80 => S=1)
btsti  r1, 0x1f
bt     elevated
subi   r14, 1
cmpnei r14, 0
bt     elevate
br     ret

# ---- Load args and derive the data buffer ----
elevated:
ld.w   r3, (r5, 0)        # arg0 (cursor)
ld.w   r4, (r5, 4)        # arg1 (END, inclusive)
mov    r6, r5
addi   r6, 0x18           # r6 = DATA START (MBOX+0x18)
mov    r11, r6
movi   r1, 1
lsli   r1, 10
addu   r11, r1            # r11 = DATA END (START + 0x400)

mov    r10, r5
addi   r10, 16            # r10 = MBOX+0x10 (STATUS/COUNT/DONE/PASS)
movi   r8, 0              # n = 0
bmaski r9, 8              # CAP = 255
movi   r12, 0x55
st.b   r12, (r10, 0)      # STATUS = 0x55 (RAN)

# ---- PASS-byte fault handling: honor SKIP=1, then clear PASS to 0 ----
ld.b   r7, (r10, 3)       # read host SKIP request (MBOX+0x13)
movi   r1, 0
st.b   r1, (r10, 3)       # clear PASS: a trap from here leaves PASS=0
cmpnei r7, 0
bf     noskip
addi   r3, 1              # SKIP: advance cursor past faulting byte
noskip:
loop:
cmphs  r4, r3             # C = (END >= cur)
bf     range_done         # cur > END -> whole range complete
cmphs  r6, r11            # C = (dst >= DATA END)
bt     wdone
cmpne  r8, r9             # C = (n != 255)
bf     wdone
st.w   r3, (r5, 0)        # persist cursor before read (trap leaves arg0 = dead addr)
ld.b   r7, (r3, 0)        # *** faults abort here; arg0 = this addr, PASS = 0 ***
st.b   r7, (r6, 0)
addi   r3, 1
addi   r6, 1
addi   r8, 1
st.b   r8, (r10, 1)       # incremental COUNT keeps good prefix on fault
br     loop
range_done:
movi   r1, 1
st.b   r1, (r10, 2)       # DONE = 1 (MBOX+0x12)
wdone:
st.w   r3, (r5, 0)        # persist next cursor
st.b   r8, (r10, 1)       # final COUNT
movi   r1, 0x55
st.b   r1, (r10, 3)       # PASS = 0x55 (window completed normally)

# ---- Drop back to user mode, then return ----
drop:
mfcr   r1, psr
bclri  r1, 0x1f
mtcr   r1, psr
ret:
.hword 0x0068             # ldm r8-r15, (r0)
addi   r0, 32
jmp    r15
