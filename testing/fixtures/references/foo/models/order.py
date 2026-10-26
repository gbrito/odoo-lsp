class Order(models.Model):
    _name = "ref.order"

    amount = fields.Float()
    total = fields.Float(compute="_compute_total")

    @api.depends("amount")
    def _compute_total(self):
        for order in self:
            order.total = order.amount * 2

    def action_recompute(self):
        self._compute_total()
