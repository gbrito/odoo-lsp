class BaseModel(metaclass=MetaModel):
    __slots__ = ['env', '_ids', '_prefetch_ids']

    def browse(self, ids=()) -> Self:
        return self._browse(self.env, ids, ids)

    def sudo(self, flag=True) -> Self:
        return self.with_env(self.env(su=flag))

    @api.returns('self')
    def search(self, domain, offset=0, limit=None, order=None):
        return self._search(domain)

    def exists(self) -> Self:
        return self

    def ensure_one(self) -> Self:
        return self

    def filtered(self, func) -> Self:
        return self

    def create(self, vals_list) -> Self:
        return self

    def write(self, vals) -> bool:
        return True

    def unlink(self) -> bool:
        return True

    def mapped(self, func):
        return self

    def grouped(self, key):
        return {}

    def read(self, fields=None, load='_classic_read'):
        return []

    def flush_model(self, fnames=None):
        return None

    def _where_calc(self, domain, active_test=True):
        return None

    # Extra recordset-preserving methods exercised by this fixture only;
    # kept out of the shared testing/orm_stub to leave its completion lists stable.
    def copy(self, default=None) -> Self:
        return self

    def sorted(self, key=None, reverse=False) -> Self:
        return self

    def filtered_domain(self, domain) -> Self:
        return self

    def with_context(self, *args, **kwargs) -> Self:
        return self

    def with_user(self, user) -> Self:
        return self

    def with_company(self, company) -> Self:
        return self

    def with_env(self, env) -> Self:
        return self

    def concat(self, *args) -> Self:
        return self
