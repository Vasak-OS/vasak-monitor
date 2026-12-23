/**
 * La competencia por la VRAM de la vista de Recursos: quién se está llevando la
 * memoria de video. Es una consulta aparte (`competencia_gpu`) que se hace siempre:
 * una NVIDIA propietaria no aparece en `gpus` pero sí tiene procesos.
 */
import { afterEach, beforeAll, describe, expect, test } from 'bun:test';
import { mount, type VueWrapper } from '@vue/test-utils';
import { nextTick } from 'vue';
import ResourcesView from '@/views/ResourcesView.vue';
import { invocaciones, olvidarTodo, responderInvoke } from './dobles';

const GPU = { nombre: 'amdgpu', vram_total: 2_000_000_000, vram_usada: 1_000_000_000, uso: 10 };

const RECURSOS = {
	cpu: 12,
	nucleos: 8,
	ram_usada: 8_000_000_000,
	ram_total: 16_000_000_000,
	ram_cache: 0,
	swap: 0,
	bajada: 0,
	subida: 0,
	discos: [],
	gpus: [GPU],
};

const PROCESOS = [
	{ pid: 10, nombre: 'juego', vram: 900_000_000, uso: 40 },
	{ pid: 20, nombre: 'navegador', vram: 300_000_000, uso: null },
];

const montadas: VueWrapper[] = [];

afterEach(() => {
	for (const w of montadas.splice(0)) w.unmount();
	olvidarTodo();
});

beforeAll(() => {
	olvidarTodo();
});

async function montar(recursos: unknown, procesos: unknown) {
	responderInvoke('recursos', recursos);
	responderInvoke('competencia_gpu', procesos);
	const wrapper = mount(ResourcesView, { props: { interval: 100000, active: true } });
	montadas.push(wrapper);
	for (let i = 0; i < 4; i++) {
		await new Promise((hecho) => setTimeout(hecho, 0));
		await nextTick();
	}
	return wrapper;
}

describe('la competencia por la VRAM', () => {
	test('con GPU y procesos, lista cada programa con su VRAM', async () => {
		const wrapper = await montar(RECURSOS, PROCESOS);
		const texto = wrapper.text();
		expect(texto).toContain('recursos.gpuCompetencia');
		expect(texto).toContain('juego');
		expect(texto).toContain('navegador');
		expect(invocaciones).toContain('competencia_gpu');
	});

	test('sin GPU en la lista pero con procesos de VRAM, la sección se dibuja igual', async () => {
		// Una NVIDIA con el controlador propietario no publica su VRAM total por
		// sysfs: `gpus` viene vacío y aun así hay procesos compitiendo.
		const wrapper = await montar({ ...RECURSOS, gpus: [] }, PROCESOS);
		expect(invocaciones).toContain('competencia_gpu');
		const texto = wrapper.text();
		expect(texto).toContain('recursos.gpuCompetencia');
		expect(texto).toContain('juego');
	});

	test('sin GPU y sin procesos no hay sección', async () => {
		const wrapper = await montar({ ...RECURSOS, gpus: [] }, []);
		expect(invocaciones).toContain('competencia_gpu');
		expect(wrapper.text()).not.toContain('recursos.gpuCompetencia');
	});

	test('con GPU pero sin procesos que mostrar no hay sección vacía', async () => {
		const wrapper = await montar(RECURSOS, []);
		expect(invocaciones).toContain('competencia_gpu');
		expect(wrapper.text()).not.toContain('recursos.gpuCompetenciaExplicada');
	});
});
