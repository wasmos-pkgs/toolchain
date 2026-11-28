/* long double comparisons are calls into the compiler runtime (__eqtf2, __lttf2, __unordtf2,
 * ...). They returned a 64-bit long where the compiler expects an i32, so wasm-ld made every
 * call a trap. printf formats every float through long double. */
#include <math.h>
#include <stdio.h>
#include <stdlib.h>

int main(void)
{
	volatile long double a = 1.5L, b = 2.5L, n = NAN;
	printf("eq %d ne %d lt %d le %d gt %d ge %d\n", a == b, a != b, a < b, a <= b, a > b,
		a >= b);
	printf("nan eq %d unordered %d isnan %d\n", n == n, isunordered(n, a), isnan(n));
	printf("%f %.3Lf %g %e\n", 1.5, b, 0.25, 1e10);
	printf("strtold %.2Lf\n", strtold("3.25", 0));
	return 0;
}
