class Line(models.Model):
    _name = "ref.line"

    order_id = fields.Many2one("ref.order")
    amount = fields.Float(related="order_id.amount")

    @api.depends("order_id.amount")
    def _compute_big(self):
        big = self.mapped("order_id.amount")
        lines = self.search([("order_id.amount", ">", 10)])
        return self.order_id.amount + self.amount
