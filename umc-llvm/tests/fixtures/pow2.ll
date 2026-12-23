; power-of-2 mul/sdiv/udiv/urem lowered to shifts/and; negative inputs catch ashr-vs-sdiv rounding
; m=-7*8=-56, a=-7/4=-1, b=-8/4=-2, c=7/4=1, u=0xFFFFFFF9 udiv 2^28=15, rm=0xFFFFFFF9 urem 16=9
; returns m + 1000a + 10000b + 100000c + 1000000u + 10rm = 15079034

define i32 @ops(i32 %n7, i32 %n8, i32 %p7) {
entry:
  %m = mul i32 %n7, 8
  %a = sdiv i32 %n7, 4
  %b = sdiv i32 %n8, 4
  %c = sdiv i32 %p7, 4
  %u = udiv i32 %n7, 268435456
  %rm = urem i32 %n7, 16
  %a1 = mul i32 %a, 1000
  %b1 = mul i32 %b, 10000
  %c1 = mul i32 %c, 100000
  %u1 = mul i32 %u, 1000000
  %rm1 = mul i32 %rm, 10
  %s0 = add i32 %m, %a1
  %s1 = add i32 %s0, %b1
  %s2 = add i32 %s1, %c1
  %s3 = add i32 %s2, %u1
  %s4 = add i32 %s3, %rm1
  ret i32 %s4
}

define i32 @main() {
entry:
  %r = call i32 @ops(i32 -7, i32 -8, i32 7)
  ret i32 %r
}
